//! The agent loop against a scripted provider, the real QuickJS engine and the real tool host
//! in a temp project. No network.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ader_config::{Config, Sandbox, SandboxBackend};
use ader_core::{tool_description, Agent, Event, Exit, Prefix, Report, Task, CODEMODE, HINT};
use ader_engine::QuickJs;
use ader_engine::{CallContext, HostError};
use ader_hooks::Redactor;
use ader_llm::{LlmError, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage};
use ader_tools::ProjectAccess;
use ader_tools::{CatalogBuilder, NamespaceInfo, Source, ToolCatalog, ToolEntry, ToolProvider};
use serde_json::{json, Value};
use tempfile::TempDir;

type Seen = Arc<Mutex<Vec<Request>>>;

struct Fake {
    replies: Mutex<VecDeque<Result<Response, LlmError>>>,
    seen: Seen,
    /// Streams the text in deltas of this many characters (the whole text in one when None).
    delta_chars: Option<usize>,
}

impl Provider for Fake {
    fn send(
        &self,
        req: &Request,
        _cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        self.seen.lock().unwrap().push(req.clone());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(LlmError::Stream("the fake provider has no more replies".into())));
        if let Ok(r) = &reply {
            match self.delta_chars {
                Some(n) => {
                    let chars: Vec<char> = r.text.chars().collect();
                    for part in chars.chunks(n) {
                        on_event(StreamEvent::TextDelta(&part.iter().collect::<String>()));
                    }
                }
                None => on_event(StreamEvent::TextDelta(&r.text)),
            }
        }
        reply
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage { input, output, cache_read: 0, cache_write: 0 }
}

fn response(text: &str, tool_uses: Vec<ToolUse>, stop: StopReason, usage: Usage) -> Response {
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for t in &tool_uses {
        blocks.push(json!({"type": "tool_use", "id": t.id, "name": t.name, "input": t.input}));
    }
    Response {
        id: "msg".into(),
        model: "claude-haiku-5-5".into(),
        blocks,
        text: text.into(),
        tool_uses,
        stop_reason: stop,
        usage,
        known: ader_llm::UsageKnown::ALL,
        reported_cost_usd: None,
        total_tokens: None,
        cache_write_5m: 0,
        earlier_attempts: Vec::new(),
    }
}

fn tool_use(id: &str, name: &str, input: Value) -> ToolUse {
    ToolUse { id: id.into(), name: name.into(), input, invalid: None }
}

fn script(id: &str, code: &str) -> Response {
    response("", vec![tool_use(id, "codemode", json!({ "code": code }))], StopReason::ToolUse, usage(100, 10))
}

fn done(text: &str) -> Response {
    response(text, vec![], StopReason::EndTurn, usage(100, 10))
}

struct Harness {
    dir: TempDir,
    config: Config,
    redactor: Option<Redactor>,
    prompt: String,
    delta_chars: Option<usize>,
    spill_allowance: Option<u64>,
    tools: Option<(Arc<ToolCatalog>, Arc<dyn ToolProvider>)>,
}

struct Run {
    report: Report,
    requests: Vec<Request>,
    events: Vec<Event>,
}

impl Harness {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            // The helper of the sandbox is the `ader` binary, which these tests are not; the
            // sandbox has its own tests in `ader-tools` and `ader-sandbox`.
            config: Config {
                sandbox: Sandbox { backend: SandboxBackend::Off, ..Config::default().sandbox },
                ..Config::default()
            },
            redactor: None,
            prompt: "do the task".to_owned(),
            delta_chars: None,
            spill_allowance: None,
            tools: None,
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn run(&self, replies: Vec<Result<Response, LlmError>>) -> Run {
        self.run_with(replies, &AtomicBool::new(false), true)
    }

    fn run_with(&self, replies: Vec<Result<Response, LlmError>>, cancel: &AtomicBool, session: bool) -> Run {
        let seen: Seen = Arc::default();
        let provider =
            Fake { replies: Mutex::new(replies.into()), seen: seen.clone(), delta_chars: self.delta_chars };
        let mut agent = Agent::new(Box::new(provider), Box::new(QuickJs));
        if let Some(r) = &self.redactor {
            agent = agent.with_redactor(r.clone());
        }
        if let Some(bytes) = self.spill_allowance {
            agent = agent.with_spill_allowance(bytes);
        }
        if let Some((catalog, provider)) = &self.tools {
            agent = agent.with_catalog(catalog.clone()).with_provider(Source::Mcp, provider.clone());
        }
        let task = Task { prompt: &self.prompt, project_root: self.path(), config: &self.config, session };
        let mut events = Vec::new();
        let report = agent.run(&task, cancel, &mut |e| {
            events.push(e);
        });
        let requests = seen.lock().unwrap().clone();
        Run { report, requests, events }
    }
}

fn ok(r: Response) -> Result<Response, LlmError> {
    Ok(r)
}

fn last_tool_results(req: &Request) -> Vec<(&str, &str, bool)> {
    req.messages
        .iter()
        .rev()
        .take_while(|m| matches!(m, Message::ToolResult { .. }))
        .filter_map(|m| match m {
            Message::ToolResult { tool_use_id, content, is_error, .. } => {
                Some((tool_use_id.as_str(), content.as_str(), *is_error))
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn without_cache_flags(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .cloned()
        .map(|mut m| {
            match &mut m {
                Message::User { cache, .. } | Message::ToolResult { cache, .. } => *cache = false,
                Message::Assistant { .. } => {}
            }
            m
        })
        .collect()
}

fn flagged_messages(req: &Request) -> Vec<usize> {
    req.messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            matches!(m, Message::User { cache: true, .. } | Message::ToolResult { cache: true, .. })
        })
        .map(|(i, _)| i)
        .collect()
}

/// A task of `turns` model responses: `turns - 1` scripts, then the final answer.
fn task_of(turns: usize) -> Vec<Result<Response, LlmError>> {
    let mut replies: Vec<_> = (1..turns).map(|i| ok(script(&format!("t{i}"), "return 1"))).collect();
    replies.push(ok(done("finished")));
    replies
}

fn session_lines(report: &Report) -> Vec<Value> {
    let text = fs::read_to_string(report.session_path.as_ref().unwrap()).unwrap();
    text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn two_script_task_changes_a_file() {
    let h = Harness::new();
    fs::write(h.path().join("a.txt"), "hello").unwrap();
    let run = h.run(vec![
        ok(script("t1", "return await tools.fs.read({ path: 'a.txt' })")),
        ok(script("t2", "await tools.fs.write({ path: 'a.txt', content: 'hello world' }); return 'written'")),
        ok(done("Changed a.txt.")),
    ]);
    assert_eq!(run.report.exit, Exit::Ok);
    assert_eq!(run.report.final_text, "Changed a.txt.");
    assert_eq!((run.report.turns, run.report.scripts, run.report.scripts_failed), (3, 2, 0));
    assert_eq!(fs::read_to_string(h.path().join("a.txt")).unwrap(), "hello world");

    let first = last_tool_results(&run.requests[1]);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0, "t1");
    assert!(first[0].1.starts_with("Script completed in "), "{}", first[0].1);
    assert!(first[0].1.ends_with("\nhello"), "{}", first[0].1);
    assert!(!first[0].2);
    let second = last_tool_results(&run.requests[2]);
    assert!(second[0].1.ends_with("\nwritten"), "{}", second[0].1);
}

#[test]
fn requests_carry_one_tool_and_an_append_only_history() {
    let h = Harness::new();
    let run = h.run(task_of(5));
    assert_eq!(run.requests.len(), 5);
    for req in &run.requests {
        assert_eq!(req.tool.name, "codemode");
    }
    for (earlier, later) in run.requests.iter().zip(run.requests.iter().skip(1)) {
        let before = without_cache_flags(&earlier.messages);
        let after = without_cache_flags(&later.messages);
        assert_eq!(after[..before.len()], before[..], "earlier messages must not change");
        assert!(after.len() > before.len());
        assert!(matches!(after[before.len()], Message::Assistant { .. }));
    }
    // Assistant blocks are replayed exactly as returned.
    let last = &run.requests[4];
    let blocks: Vec<&Vec<Value>> = last
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::Assistant { blocks } => Some(blocks),
            _ => None,
        })
        .collect();
    assert_eq!(blocks.len(), 4);
    for (i, b) in blocks.iter().enumerate() {
        assert_eq!(b[0]["id"], format!("t{}", i + 1));
        assert_eq!(b[0]["input"], json!({"code": "return 1"}));
    }
}

#[test]
fn cache_breakpoints_are_at_most_four_and_where_specified() {
    for turns in [1usize, 2, 5] {
        let h = Harness::new();
        let run = h.run(task_of(turns));
        for (n, req) in run.requests.iter().enumerate() {
            let n = n + 1;
            let flags = flagged_messages(req);
            let system: Vec<bool> = req.system.iter().map(|b| b.cache).collect();
            assert_eq!(system, [true, true], "turns={turns} request {n}");
            let last = 2 * n - 2;
            let expected: Vec<usize> = if n == 1 { vec![0] } else { vec![last - 2, last] };
            assert_eq!(flags, expected, "turns={turns} request {n}");
            assert!(system.iter().filter(|c| **c).count() + flags.len() <= 4);
        }
    }
}

#[test]
fn stored_history_carries_no_cache_flags() {
    // A flag set on turn n must be gone again in turn n+1 unless it is one of that turn's two.
    let h = Harness::new();
    let run = h.run(task_of(5));
    let req = &run.requests[4];
    assert_eq!(flagged_messages(req), [6, 8]);
    assert!(matches!(req.messages[4], Message::ToolResult { cache: false, .. }));
}

#[test]
fn pause_turn_is_resent() {
    let h = Harness::new();
    let run =
        h.run(vec![ok(response("thinking", vec![], StopReason::PauseTurn, usage(10, 1))), ok(done("ok"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    assert_eq!(run.requests.len(), 2);
    assert!(matches!(run.requests[1].messages.last(), Some(Message::Assistant { .. })));
    assert_eq!(flagged_messages(&run.requests[1]), [0]);
}

fn session_hashes(run: &Run) -> Vec<String> {
    session_lines(&run.report)
        .iter()
        .filter(|l| l["type"] == "assistant")
        .map(|l| l["prefix_hash"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn prefix_hash_is_stable_across_turns_time_and_directory_contents() {
    let h = Harness::new();
    let first = h.run(task_of(4));
    let hashes = session_hashes(&first);
    assert_eq!(hashes.len(), 4);
    assert!(hashes.iter().all(|x| *x == hashes[0]));
    assert_eq!(hashes[0], Prefix::new(&h.config).hash);
    assert_eq!(hashes[0].len(), 64);

    std::thread::sleep(Duration::from_millis(1100));
    fs::write(h.path().join("new.txt"), "x").unwrap();
    fs::create_dir(h.path().join("sub")).unwrap();
    let second = h.run(task_of(2));
    assert_eq!(session_hashes(&second)[0], hashes[0]);
    assert_eq!(second.requests[0].system, first.requests[0].system);
    assert_eq!(second.requests[0].tool, first.requests[0].tool);

    let other = Harness::new();
    fs::write(other.path().join("different.md"), "other project").unwrap();
    assert_eq!(session_hashes(&other.run(task_of(1)))[0], hashes[0]);
}

#[test]
fn prefix_hash_changes_with_config_and_hint_but_not_key_order() {
    let base = Prefix::new(&Config::default()).hash;
    let mut longer = Config::default();
    longer.budget.script_s += 1;
    assert_ne!(Prefix::new(&longer).hash, base);
    let mut no_hint = Config::default();
    no_hint.hooks.hint = false;
    assert_ne!(Prefix::new(&no_hint).hash, base);

    let a = Config::parse(
        "[allow]\nread = [\"b\", \"a\"]\nexec = [\"git\"]\n[budget]\nscript_s = 5\ntokens = 9\n",
        Path::new("a"),
    )
    .unwrap();
    let b = Config::parse(
        "[budget]\ntokens = 9\nscript_s = 5\n[allow]\nexec = [\"git\"]\nread = [\"a\", \"b\"]\n",
        Path::new("b"),
    )
    .unwrap();
    assert_eq!(Prefix::new(&a).hash, Prefix::new(&b).hash);
}

#[test]
fn hint_off_removes_exactly_the_hint() {
    let on = tool_description(true);
    let off = tool_description(false);
    assert_eq!(off, CODEMODE);
    assert_eq!(on.strip_suffix(HINT), Some(off.as_str()));
    for needle in ["node -e", "tools.exec", "scratch"] {
        assert!(HINT.contains(needle), "{needle}");
    }

    let mut h = Harness::new();
    assert_eq!(h.run(task_of(1)).requests[0].tool.description, on);
    h.config.hooks.hint = false;
    assert_eq!(h.run(task_of(1)).requests[0].tool.description, off);
}

#[test]
fn system_prompt_has_system_text_declarations_and_config_section() {
    let h = Harness::new();
    let req = &h.run(task_of(1)).requests[0];
    assert_eq!(req.system.len(), 2);
    assert!(req.system[0].text.contains("coding agent"));
    assert!(req.system[0].text.contains("declare const tools"));
    assert_eq!(req.system[1].text, h.config.prompt_section());
    assert_eq!(req.tool.input_schema["required"], json!(["code"]));
}

#[test]
fn discover_omitted_signatures_without_changing_the_prefix_or_exposing_another_tool() {
    let mut h = Harness::new();
    let default = Prefix::new(&h.config);
    h.config.budget.declaration_tokens = 0;
    let compact = Prefix::new(&h.config);
    assert_ne!(compact.hash, default.hash);
    assert!(!compact.system[0].text.contains("read(args:"));
    assert!(compact.system[0].text.contains("fs.read"));
    let code = "return [api(), typeof tools.api, await api(['fs.read', 'exec']), await api('fs')]";
    let run = h.run(vec![ok(script("t1", code)), ok(done("ok"))]);
    assert_eq!(run.report.scripts_failed, 0);
    for request in &run.requests {
        assert_eq!(request.tool, compact.tool);
        assert_eq!(request.system, compact.system);
    }
    let output = last_tool_results(&run.requests[1])[0].1;
    let (_, json) = output.split_once('\n').unwrap();
    let result: Value = serde_json::from_str(json).unwrap();
    assert_eq!(result[0].as_array().unwrap().len(), 6);
    assert_eq!(result[1], "undefined");
    let requested = result[2].as_str().unwrap();
    assert_eq!(requested.matches("tools.fs.read(args:").count(), 2);
    assert!(requested.contains("tools.exec(args:"));
    assert!(!requested.contains("tools.fs.write("));
    let namespace = result[3].as_str().unwrap();
    assert!(namespace.contains("tools.fs.write("));
    assert!(!namespace.contains("tools.exec("));
}

#[test]
fn endless_script_fails_naming_the_budget_and_the_loop_continues() {
    let mut h = Harness::new();
    h.config.budget.script_s = 1;
    let run = h.run(vec![ok(script("t1", "while (true) {}")), ok(done("gave up"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    assert_eq!((run.report.scripts, run.report.scripts_failed), (1, 1));
    let result = last_tool_results(&run.requests[1]);
    assert!(result[0].2, "is_error");
    for needle in ["budget.script_s", "\"limit\":1", "\"hint\"", "Split the work"] {
        assert!(result[0].1.contains(needle), "missing {needle}: {}", result[0].1);
    }
    assert!(run.events.iter().any(|e| matches!(e, Event::ScriptFinished { ok: false, .. })));
}

/// The limit it set itself is the one to raise; the budget says how far.
#[test]
fn a_script_that_ran_out_of_its_own_time_is_told_about_that_limit() {
    let mut h = Harness::new();
    h.config.budget.script_s = 60;
    let own = "// @options: {\"timeout_ms\": 100}\nwhile (true) {}";
    let run = h.run(vec![ok(script("t1", own)), ok(done("gave up"))]);
    let result = last_tool_results(&run.requests[1])[0].1.to_string();
    for needle in ["\"rule\":\"timeout_ms\"", "\"limit\":100", "@options", "60 s"] {
        assert!(result.contains(needle), "missing {needle}: {result}");
    }
    assert!(!result.contains("Split the work"), "{result}");
}

#[test]
fn write_outside_the_allowed_paths_reaches_the_model_as_a_violation() {
    let mut h = Harness::new();
    h.config.allow.write = vec!["src".into()];
    let run = h.run(vec![
        ok(script("t1", "await tools.fs.write({ path: 'outside.txt', content: 'x' })")),
        ok(done("blocked")),
    ]);
    let result = last_tool_results(&run.requests[1]);
    assert!(result[0].2);
    for needle in ["Violation", "\"rule\":\"allow.write\"", "\"hint\""] {
        assert!(result[0].1.contains(needle), "missing {needle}: {}", result[0].1);
    }
    assert!(!h.path().join("outside.txt").exists());
}

#[test]
fn unknown_tools_and_bad_inputs_get_error_results_and_results_return_together() {
    let h = Harness::new();
    let run = h.run(vec![
        ok(response(
            "",
            vec![
                tool_use("a", "bash", json!({"command": "ls"})),
                tool_use("b", "codemode", json!({})),
                tool_use("c", "codemode", json!({"code": "return 'ran'"})),
            ],
            StopReason::ToolUse,
            usage(10, 1),
        )),
        ok(done("ok")),
    ]);
    let results = last_tool_results(&run.requests[1]);
    assert_eq!(results.iter().map(|r| r.0).collect::<Vec<_>>(), ["a", "b", "c"]);
    assert!(results[0].2 && results[0].1.contains("only tool is `codemode`"));
    assert!(results[1].2 && results[1].1.contains("string field `code`"));
    // A turn runs all its calls or none: the valid call is not run beside the two the tool refused.
    assert!(results[2].2 && results[2].1.contains("Not run"), "{}", results[2].1);
    // A refused tool use counts as a failed script.
    assert_eq!((run.report.scripts, run.report.scripts_failed), (3, 3));
    assert_eq!(
        events_of_scripts(&run),
        [(1, None), (1, Some(false)), (2, None), (2, Some(false)), (3, None), (3, Some(false))]
    );
}

#[test]
fn a_call_that_fails_the_tool_schema_stops_every_sibling_in_either_order() {
    for bad in [json!({}), json!({"code": 5}), json!({"code": null}), json!({"cod": "1"})] {
        for bad_first in [true, false] {
            let h = Harness::new();
            let good = tool_use("g", "codemode", json!({"code": "return 'ran'"}));
            let bad = tool_use("b", "codemode", bad.clone());
            let calls = if bad_first { vec![bad, good] } else { vec![good, bad] };
            let run = h.run(vec![ok(response("", calls, StopReason::ToolUse, usage(10, 1))), ok(done("ok"))]);
            let results = last_tool_results(&run.requests[1]);
            assert_eq!(results.len(), 2);
            for (id, content, is_error) in &results {
                assert!(*is_error, "{id}: {content}");
                assert!(!content.ends_with("ran"), "{id}: {content}");
            }
            let good_result = results.iter().find(|r| r.0 == "g").unwrap();
            assert!(good_result.1.contains("Not run"), "{}", good_result.1);
            assert_eq!((run.report.scripts, run.report.scripts_failed), (2, 2));
        }
    }
}

#[test]
fn input_is_checked_against_the_advertised_schema_and_one_that_fails_stops_its_siblings() {
    // The schema allows exactly one property, `code`, a string: another one, or none, or another type, fails it.
    for bad in [
        json!({"code": "return 43", "extra": true}),
        json!({"extra": 1}),
        json!({"code": "return 1", "additionalProperties": {}}),
        json!({"code": ["return 1"]}),
        json!({"code": {"a": 1}}),
    ] {
        for single in [true, false] {
            let h = Harness::new();
            let good = tool_use("g", "codemode", json!({"code": "return 'ran'"}));
            let call = tool_use("b", "codemode", bad.clone());
            let calls = if single { vec![call] } else { vec![call, good] };
            let n = calls.len() as u32;
            let run = h.run(vec![ok(response("", calls, StopReason::ToolUse, usage(10, 1))), ok(done("ok"))]);
            let results = last_tool_results(&run.requests[1]);
            assert_eq!(results.len(), n as usize);
            for (id, content, is_error) in &results {
                assert!(*is_error, "{id}: {content}");
                assert!(!content.ends_with("ran") && !content.contains("43"), "{id}: {content}");
            }
            assert_eq!((run.report.scripts, run.report.scripts_failed), (n, n), "{bad:?}");
        }
    }
}

#[test]
fn store_lives_for_the_task() {
    let h = Harness::new();
    let run = h.run(vec![
        ok(script("t1", "store('n', 41)")),
        ok(script("t2", "return load('n') + 1")),
        ok(done("ok")),
    ]);
    assert!(last_tool_results(&run.requests[2])[0].1.ends_with("\n42"));
}

#[test]
fn token_budget_stops_the_task_without_further_calls_or_scripts() {
    let mut h = Harness::new();
    h.config.budget.tokens = 150;
    let run = h.run(vec![
        ok(script("t1", "return 1")),
        ok(script("t2", "await tools.fs.write({ path: 'late.txt', content: 'x' })")),
        ok(script("t3", "return 3")),
    ]);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    assert_eq!(run.report.exit.code(), 3);
    assert_eq!(run.requests.len(), 2, "no model call after the budget is used up");
    assert_eq!(run.report.scripts, 1, "the second response's script must not run");
    assert!(!h.path().join("late.txt").exists());
    assert!(run.events.contains(&Event::BudgetExceeded { rule: "budget.tokens", used: 220, limit: 150 }));
    let text = &run.report.final_text;
    assert!(text.contains("budget of 150 tokens") && text.contains("after 2 turns"), "{text}");
    assert!(text.contains("1 script ran"), "{text}");
}

#[test]
fn a_token_budget_used_to_the_last_token_ends_the_task_like_one_that_is_passed() {
    let mut h = Harness::new();
    h.config.budget.tokens = usage_total(&script("t1", "return 1").usage);
    let limit = h.config.budget.tokens;
    let used_up = Event::BudgetExceeded { rule: "budget.tokens", used: limit, limit };
    // Nothing is left for the call that would take the script's result.
    let run = h.run(vec![ok(script("t1", "return 1")), ok(done("no"))]);
    assert_eq!((run.report.exit, run.report.scripts, run.requests.len()), (Exit::BudgetExceeded, 0, 1));
    assert!(run.events.contains(&used_up), "{:?}", run.events);
    // Nor for another try after a failure that was billed.
    let billed = ader_llm::Billing::anthropic(Usage { input: limit, ..Usage::default() });
    let run = h.run(vec![Err(LlmError::Overloaded { status: 529 }.with_earlier(vec![billed]))]);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    assert!(run.events.contains(&used_up), "{:?}", run.events);
    // A final answer needs no further call.
    let mut answer = done("fine");
    answer.usage = Usage { input: limit, ..Usage::default() };
    let run = h.run(vec![ok(answer)]);
    assert_eq!((run.report.exit, run.report.final_text.as_str()), (Exit::Ok, "fine"));
}

#[test]
fn refusal_max_tokens_provider_error_and_cut_off_script() {
    let h = Harness::new();

    let r = h.run(vec![ok(response("I can't help", vec![], StopReason::Refusal, usage(1, 1)))]);
    assert_eq!(r.report.exit, Exit::Error);
    assert!(r.report.error.unwrap().contains("refus"));
    assert_eq!(r.report.final_text, "I can't help");

    let r = h.run(vec![ok(response("partial", vec![], StopReason::MaxTokens, usage(1, 1)))]);
    assert_eq!(r.report.exit, Exit::Error);
    assert_eq!(r.report.final_text, "partial");
    assert_eq!(
        r.report.error.as_deref(),
        Some(
            "the model's answer was cut off at model.max_tokens (32000); raise it in ader.toml, use a lower \
             --effort or ask for less at once"
        )
    );
    // Thinking alone can use up the limit; then there is no partial answer to speak of.
    let r = h.run(vec![ok(response("", vec![], StopReason::MaxTokens, usage(1, 1)))]);
    let message = r.report.error.unwrap();
    assert!(message.starts_with("the model used up model.max_tokens (32000) before"), "{message}");

    let full = StopReason::Other("model_context_window_exceeded".into());
    let r = h.run(vec![ok(response("partial", vec![], full, usage(1, 1)))]);
    assert_eq!((r.report.exit, r.report.final_text.as_str()), (Exit::Error, "partial"));
    let message = r.report.error.unwrap();
    assert!(message.contains("fills the model's context window"), "{message}");

    let r = h.run(vec![Err(LlmError::Overloaded { status: 529 })]);
    assert_eq!((r.report.exit, r.report.error.as_deref()), (Exit::Error, Some("API overloaded (HTTP 529)")));

    let r = h.run(vec![Err(LlmError::ToolInput("cut".into()))]);
    assert_eq!(r.report.exit, Exit::Error);
    let message = r.report.error.unwrap();
    assert!(message.contains("script was cut off at model.max_tokens (32000)"), "{message}");

    let r = h.run(vec![ok(response("x", vec![], StopReason::Other("weird".into()), usage(1, 1)))]);
    assert_eq!(r.report.exit, Exit::Error);
    assert!(r.report.error.unwrap().contains("weird"));

    // A model with a limit of its own is not helped by a higher setting.
    for reply in [
        ok(response("partial", vec![], StopReason::MaxTokens, usage(1, 1))),
        Err(LlmError::ToolInput("cut".into())),
    ] {
        let message = run_priced(SHORT_MODEL, vec![reply]).0.error.unwrap();
        assert!(message.contains("cut off at 16384 tokens, the most this model writes"), "{message}");
        assert!(message.contains("ask for ") && !message.contains("max_tokens"), "{message}");
    }
}

#[test]
fn cancellation_before_and_during_a_run() {
    let h = Harness::new();
    let cancel = AtomicBool::new(true);
    let r = h.run_with(task_of(2), &cancel, false);
    assert_eq!((r.report.exit, r.requests.len()), (Exit::Cancelled, 0));
    assert_eq!(r.report.exit.code(), 130);

    let r = h.run(vec![Err(LlmError::Cancelled)]);
    assert_eq!(r.report.exit, Exit::Cancelled);

    // Cancel arrives while the first response streams in: its script must not run.
    let flag = Arc::new(AtomicBool::new(false));
    let seen: Seen = Arc::default();
    let provider = CancelOnSend { flag: flag.clone(), seen: seen.clone() };
    let agent = Agent::new(Box::new(provider), Box::new(QuickJs));
    let task = Task { prompt: "p", project_root: h.path(), config: &h.config, session: false };
    let report = agent.run(&task, &flag, &mut |_| {});
    assert_eq!(report.exit, Exit::Cancelled);
    assert_eq!(report.scripts, 0);
    assert!(!h.path().join("never.txt").exists());
}

struct CancelOnSend {
    flag: Arc<AtomicBool>,
    seen: Seen,
}

impl Provider for CancelOnSend {
    fn send(
        &self,
        req: &Request,
        _cancel: &AtomicBool,
        _on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        self.seen.lock().unwrap().push(req.clone());
        self.flag.store(true, Ordering::Relaxed);
        Ok(script("t1", "await tools.fs.write({ path: 'never.txt', content: 'x' })"))
    }
}

#[test]
fn session_file_has_ordered_lines_and_no_secret() {
    const SECRET: &str = "sk-planted-secret-9f8e7d";
    let mut h = Harness::new();
    h.redactor = Some(Redactor::new([SECRET.to_string()]));
    let run = h.run(vec![
        ok(script("t1", &format!("return '{SECRET}'"))),
        ok(script("t2", "throw new Error('boom')")),
        ok(done("done")),
    ]);
    let path = run.report.session_path.clone().unwrap();
    assert!(path.starts_with(h.path().join(".ader/sessions")));
    let name = path.file_name().unwrap().to_str().unwrap();
    let (stamp, rest) = name.split_once('-').unwrap();
    assert!(stamp.len() == 16 && stamp.ends_with('Z') && stamp.as_bytes()[8] == b'T', "{name}");
    assert!(rest
        .strip_suffix(".jsonl")
        .is_some_and(|r| r.len() == 8 && r.chars().all(|c| c.is_ascii_hexdigit())));

    let lines = session_lines(&run.report);
    let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        ["session", "user", "assistant", "tool_result", "assistant", "tool_result", "assistant", "summary"]
    );
    assert_eq!(lines[0]["engine"], "quickjs");
    assert_eq!(lines[0]["model"], "claude-haiku-5-5");
    assert_eq!(lines[2]["stop_reason"], "tool_use");
    assert_eq!(lines[2]["usage"]["input"], 100);
    assert_eq!(lines[5]["is_error"], true);
    assert!(lines[3]["duration_s"].is_number());
    let summary = &lines[7];
    assert_eq!(summary["exit"], "ok");
    assert_eq!(
        (summary["turns"].as_u64(), summary["scripts"].as_u64(), summary["scripts_failed"].as_u64()),
        (Some(3), Some(2), Some(1))
    );
    assert!(summary["cost_usd"].is_number() && summary["wall_s"].is_number());

    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(SECRET), "secret leaked into the session log");
    assert!(raw.contains("[redacted]"));
}

#[test]
fn a_broken_session_log_does_not_fail_the_task() {
    let h = Harness::new();
    fs::write(h.path().join(".ader"), "a file where the directory should be").unwrap();
    let run = h.run(task_of(2));
    assert_eq!(run.report.exit, Exit::Ok);
    assert!(run.report.session_path.is_none());
    let errors = run.events.iter().filter(|e| matches!(e, Event::SessionError(_))).count();
    assert_eq!(errors, 1);
}

#[test]
fn no_session_writes_no_file() {
    let h = Harness::new();
    let run = h.run_with(task_of(1), &AtomicBool::new(false), false);
    assert!(run.report.session_path.is_none());
    assert!(!h.path().join(".ader/sessions").exists());
}

#[test]
fn report_sums_usage_cost_and_cache_hit_rate() {
    let h = Harness::new();
    let first = Usage { input: 10, output: 5, cache_read: 0, cache_write: 90 };
    let second = Usage { input: 10, output: 5, cache_read: 90, cache_write: 10 };
    let run = h.run(vec![
        ok(response(
            "",
            vec![tool_use("t1", "codemode", json!({"code": "return 1"}))],
            StopReason::ToolUse,
            first,
        )),
        ok(response("end", vec![], StopReason::EndTurn, second)),
    ]);
    assert_eq!(run.report.usage, Usage { input: 20, output: 10, cache_read: 90, cache_write: 100 });
    assert!((run.report.cache_hit_rate.unwrap() - 90.0 / 210.0).abs() < 1e-9);
    assert!(run.report.cost_usd.unwrap() > 0.0);
    let rates: Vec<Option<f64>> = run
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Turn { cache_hit_rate, .. } => Some(*cache_hit_rate),
            _ => None,
        })
        .collect();
    assert_eq!(rates[0], Some(0.0));
    assert!((rates[1].unwrap() - 90.0 / 110.0).abs() < 1e-9);
}

// ---- review fixes ----

const BIG_OUTPUT: &str = "text('x'.repeat(100000))";

fn events_of_scripts(run: &Run) -> Vec<(u32, Option<bool>)> {
    run.events
        .iter()
        .filter_map(|e| match e {
            Event::ScriptStarted { index } => Some((*index, None)),
            Event::ScriptFinished { index, ok, .. } => Some((*index, Some(*ok))),
            _ => None,
        })
        .collect()
}

#[test]
fn truncated_output_names_a_project_relative_file_that_a_script_can_read() {
    let h = Harness::new();
    let read_back = "const runs = await tools.fs.list({ path: '.ader/tmp' }); \
                     const l = await tools.fs.list({ path: runs.entries[0].path }); \
                     return (await tools.fs.read({ path: l.entries[0].path, offset: 0, length: 8 })).text";
    let run = h.run(vec![ok(script("t1", BIG_OUTPUT)), ok(script("t2", read_back)), ok(done("ok"))]);
    let first = last_tool_results(&run.requests[1])[0].1.to_owned();
    assert!(first.contains("Full output: .ader/tmp/run-"), "{first}");
    assert!(!first.contains(h.path().to_str().unwrap()), "absolute path leaked: {first}");
    let second = last_tool_results(&run.requests[2]);
    assert!(!second[0].2 && second[0].1.ends_with("\nxxxxxxxx"), "{}", second[0].1);
}

#[test]
fn overlapping_tasks_clean_up_only_their_own_script_and_exec_output() {
    let mut h = Harness::new();
    h.config.allow.exec = vec!["cat".into()];
    h.config.hooks.truncate_kb = 1;
    let tmp = h.path().join(".ader/tmp");
    fs::create_dir_all(&tmp).unwrap();
    let unrelated = tmp.join("keep.txt");
    fs::write(&unrelated, "keep").unwrap();

    let code = "const r = await tools.exec({cmd:'cat', stdin:'a'.repeat(4096)}); \
                store('path', r.full_output); text('x'.repeat(100000))";
    let read_back = "return (await tools.fs.read({path:load('path')})).length";
    let seen: Seen = Arc::default();
    let provider = Fake {
        replies: Mutex::new([ok(script("a", code)), ok(script("b", read_back)), ok(done("ok"))].into()),
        seen: seen.clone(),
        delta_chars: None,
    };
    let agent = Agent::new(Box::new(provider), Box::new(QuickJs));
    let task = Task { prompt: "outer", project_root: h.path(), config: &h.config, session: false };
    let report = agent.run(&task, &AtomicBool::new(false), &mut |event| {
        if let Event::ScriptFinished { index: 1, ok: success, .. } = event {
            assert!(success);
            // Deterministically finish a second task between the first task's two scripts.
            let inner = h.run(vec![ok(script("inner", code)), Err(LlmError::Overloaded { status: 529 })]);
            assert_eq!(inner.report.exit, Exit::Error);
            assert_eq!(inner.report.scripts_failed, 0);
            assert_eq!(fs::read_to_string(&unrelated).unwrap(), "keep");
            let runs: Vec<_> =
                fs::read_dir(&tmp).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect();
            assert_eq!(runs.len(), 1);
            assert_eq!(fs::read_dir(&runs[0]).unwrap().count(), 2);
        }
    });
    assert_eq!(report.exit, Exit::Ok);
    let requests = seen.lock().unwrap();
    assert!(last_tool_results(&requests[2])[0].1.ends_with("\n4096"));
    assert_eq!(fs::read_dir(tmp).unwrap().count(), 1);
    assert!(unrelated.exists());
}

#[test]
fn the_spill_directory_is_deleted_on_every_exit_path() {
    let spill_dirs = |h: &Harness| h.path().join(".ader/tmp").exists();

    let h = Harness::new();
    let run = h.run(vec![ok(script("t1", BIG_OUTPUT)), ok(done("ok"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    assert!(!spill_dirs(&h), "after done");

    let h = Harness::new();
    let run = h.run(vec![ok(script("t1", BIG_OUTPUT)), Err(LlmError::Overloaded { status: 529 })]);
    assert_eq!(run.report.exit, Exit::Error);
    assert!(!spill_dirs(&h), "after an error");

    let mut h = Harness::new();
    h.config.budget.tokens = 150;
    let run = h.run(vec![ok(script("t1", BIG_OUTPUT)), ok(script("t2", "return 1"))]);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    assert!(!spill_dirs(&h), "after the budget");

    let h = Harness::new();
    let run = h.run(vec![ok(script("t1", BIG_OUTPUT)), Err(LlmError::Cancelled)]);
    assert_eq!(run.report.exit, Exit::Cancelled);
    assert!(!spill_dirs(&h), "after a cancel");
}

#[test]
fn the_state_directory_is_made_by_state_dir_and_a_symlink_is_refused() {
    let h = Harness::new();
    let run = h.run(task_of(1));
    assert!(run.report.session_path.is_some());
    assert_eq!(fs::read_to_string(h.path().join(".ader/.gitignore")).unwrap(), "*\n");

    let h = Harness::new();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), h.path().join(".ader")).unwrap();
    let run = h.run(vec![ok(script("t1", BIG_OUTPUT)), ok(done("ok"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    assert!(run.report.session_path.is_none());
    let errors = run.events.iter().filter(|e| matches!(e, Event::SessionError(_))).count();
    assert_eq!(errors, 1);
    assert!(last_tool_results(&run.requests[1])[0].1.contains("could not be kept"));
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0, "written through the symlink");

    let run = h.run_with(vec![ok(script("t1", BIG_OUTPUT)), ok(done("ok"))], &AtomicBool::new(false), false);
    assert_eq!(run.report.exit, Exit::Ok);
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0, "written through the symlink");
}

#[test]
fn usage_of_a_failed_call_counts_for_the_budget_and_the_report() {
    let mut h = Harness::new();
    h.config.budget.tokens = 150;
    let failed =
        LlmError::WithUsage { error: Box::new(LlmError::Stream("cut".into())), usage: usage(100, 10) };
    let run = h.run(vec![ok(script("t1", "return 1")), Err(failed)]);
    // 110 tokens answered, 110 more billed for the call that failed: over the limit of 150.
    assert_eq!(run.report.exit, Exit::Error);
    assert!(
        !run.events.iter().any(|e| matches!(e, Event::BudgetExceeded { .. })),
        "the failure is the reason"
    );
    assert!(run.report.error.as_deref().unwrap().contains("token budget of 150"));
    assert_eq!(run.report.usage, Usage { input: 200, output: 20, cache_read: 0, cache_write: 0 });

    let h = Harness::new();
    let failed =
        LlmError::WithUsage { error: Box::new(LlmError::Stream("cut".into())), usage: usage(100, 10) };
    let run = h.run(vec![Err(failed)]);
    assert_eq!(run.report.exit, Exit::Error);
    assert_eq!(run.report.usage, usage(100, 10));
    assert!(run.report.error.unwrap().contains("stream error: cut"));
}

#[test]
fn an_invalid_tool_input_is_an_error_result_and_counts_as_a_failed_script() {
    let h = Harness::new();
    let mut bad = tool_use("a", "codemode", json!({}));
    bad.invalid = Some("the tool input is not valid JSON: {\"code\": \"ret".into());
    let run = h.run(vec![ok(response("", vec![bad], StopReason::ToolUse, usage(10, 1))), ok(done("ok"))]);
    let result = last_tool_results(&run.requests[1]);
    assert!(result[0].2);
    assert!(result[0].1.starts_with("the tool input is not valid JSON: {\"code\": \"ret"), "{}", result[0].1);
    assert!(result[0].1.contains("{\"code\": \"<JavaScript>\"}"), "{}", result[0].1);
    assert_eq!((run.report.scripts, run.report.scripts_failed), (1, 1));
    assert_eq!(events_of_scripts(&run), [(1, None), (1, Some(false))]);
}

#[test]
fn cancelling_during_a_script_ends_the_task_without_another_model_call() {
    let h = Harness::new();
    let cancel = AtomicBool::new(false);
    let started = std::time::Instant::now();
    let run = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            cancel.store(true, Ordering::Relaxed);
        });
        h.run_with(vec![ok(script("t1", "while (true) {}")), ok(done("never"))], &cancel, true)
    });
    assert_eq!(run.report.exit, Exit::Cancelled);
    assert_eq!(run.requests.len(), 1, "no model call after a cancelled script");
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[test]
fn script_results_and_error_lines_are_redacted_before_the_model_sees_them() {
    const SECRET: &str = "sk-planted-secret-9f8e7d";
    let mut h = Harness::new();
    h.redactor = Some(Redactor::new([SECRET.to_string()]));
    let run = h.run(vec![
        ok(script("t1", &format!("text('key={SECRET}')"))),
        ok(script("t2", &format!("throw new Error('{SECRET}')"))),
        ok(done("done")),
    ]);
    for (i, req) in run.requests.iter().enumerate().skip(1) {
        let result = last_tool_results(req);
        assert!(!result[0].1.contains(SECRET), "request {i}: {}", result[0].1);
        assert!(result[0].1.contains("[redacted]"), "request {i}: {}", result[0].1);
    }
    for event in &run.events {
        if let Event::ScriptFinished { error: Some(line), .. } = event {
            assert!(!line.contains(SECRET), "{line}");
        }
    }
}

#[test]
fn pause_turn_is_resent_at_most_five_times_in_a_row() {
    let pause = || ok(response("", vec![], StopReason::PauseTurn, usage(10, 1)));
    let h = Harness::new();
    let mut replies: Vec<_> = (0..5).map(|_| pause()).collect();
    replies.push(ok(done("fine")));
    let run = h.run(replies);
    assert_eq!((run.report.exit, run.requests.len()), (Exit::Ok, 6));

    let run = h.run((0..8).map(|_| pause()).collect());
    assert_eq!(run.report.exit, Exit::Error);
    assert_eq!(run.requests.len(), 6, "the original request and five resends");
    assert!(run.report.error.unwrap().contains("paused"));

    // A script in between resets the count.
    let mut replies: Vec<_> = (0..4).map(|_| pause()).collect();
    replies.push(ok(script("t1", "return 1")));
    replies.extend((0..4).map(|_| pause()));
    replies.push(ok(done("fine")));
    assert_eq!(h.run(replies).report.exit, Exit::Ok);
}

#[test]
fn a_final_answer_that_crosses_the_budget_is_still_a_success() {
    let mut h = Harness::new();
    h.config.budget.tokens = 150;
    let run = h.run(vec![ok(script("t1", "return 1")), ok(done("the answer"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    assert_eq!(run.report.final_text, "the answer");
    assert_eq!(run.report.error, None);
    assert!(!run.events.iter().any(|e| matches!(e, Event::BudgetExceeded { .. })));
}

#[test]
fn a_spend_limit_is_named_as_such() {
    let h = Harness::new();
    for error in [
        LlmError::SpendLimitReached("monthly cap".into()),
        LlmError::WithUsage {
            error: Box::new(LlmError::SpendLimitReached("monthly cap".into())),
            usage: usage(1, 1),
        },
    ] {
        let run = h.run(vec![Err(error)]);
        assert_eq!(run.report.exit, Exit::Error);
        let message = run.report.error.unwrap();
        assert!(message.contains("the provider's spend limit was reached"), "{message}");
        assert!(message.contains("monthly cap") && !message.contains("rate limit"), "{message}");
    }
}

#[test]
fn the_tool_description_names_the_spill_files() {
    for needle in [".ader/tmp/", "tools.fs.read({ path, offset, length })"] {
        assert!(CODEMODE.contains(needle), "{needle}");
    }
}

/// Reports every script as cancelled without the cancel flag being set, as an engine whose
/// own deadline logic fired would.
struct CancelledEngine;

impl ader_engine::Engine for CancelledEngine {
    fn name(&self) -> &'static str {
        "cancelled"
    }

    fn run(
        &self,
        _source: &str,
        _host: Arc<dyn ader_engine::Host>,
        _limits: &ader_engine::Limits,
        _store: &mut ader_engine::Store,
        _cancel: &AtomicBool,
    ) -> ader_engine::Outcome {
        ader_engine::Outcome {
            ok: false,
            duration: Duration::ZERO,
            output: String::new(),
            truncated: None,
            error: Some(ader_engine::ScriptError {
                kind: ader_engine::ErrorKind::Cancelled,
                name: "Cancelled".into(),
                message: "cancelled".into(),
                line: None,
                fields: Default::default(),
            }),
        }
    }
}

#[test]
fn a_cancelled_outcome_ends_the_task_with_exit_cancelled() {
    let h = Harness::new();
    let seen: Seen = Arc::default();
    let provider = Fake {
        replies: Mutex::new(vec![ok(script("t1", "return 1")), ok(done("never"))].into()),
        seen: seen.clone(),
        delta_chars: None,
    };
    let agent = Agent::new(Box::new(provider), Box::new(CancelledEngine));
    let task = Task { prompt: "p", project_root: h.path(), config: &h.config, session: false };
    let report = agent.run(&task, &AtomicBool::new(false), &mut |_| {});
    assert_eq!(report.exit, Exit::Cancelled);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn huge_token_counts_saturate_instead_of_overflowing() {
    // One token is left after the first turn, so the loop goes on and sums the counts of both.
    let mut h = Harness::new();
    h.config.budget.tokens = u64::MAX;
    let huge = Usage { input: u64::MAX, output: u64::MAX, cache_read: u64::MAX, cache_write: u64::MAX };
    let mut first = script("t1", "return 1");
    first.usage = Usage { input: u64::MAX - 1, ..Usage::default() };
    let mut last = done("fin");
    last.usage = huge;
    let run = h.run(vec![ok(first), ok(last)]);
    assert_eq!(run.report.exit, Exit::Ok, "{:?}", run.report.error);
    assert_eq!(run.report.usage, huge);
    assert!(run.report.cache_hit_rate.is_some_and(f64::is_finite));
    assert!(run.report.cost_usd.is_some_and(f64::is_finite));
    let summary = session_lines(&run.report).pop().unwrap();
    assert_eq!(summary["usage"]["input"], u64::MAX);
}

#[test]
fn huge_token_counts_stop_the_task_at_the_budget() {
    let h = Harness::new();
    let mut first = script("t1", "await tools.fs.write({ path: 'late.txt', content: 'x' })");
    first.usage = Usage { input: u64::MAX, output: 1, cache_read: 1, cache_write: 1 };
    let run = h.run(vec![ok(first)]);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    assert!(!h.path().join("late.txt").exists());
}

#[test]
fn a_failed_call_over_the_budget_is_reported_as_the_error_only() {
    let mut h = Harness::new();
    h.config.budget.tokens = 150;
    let failed =
        LlmError::WithUsage { error: Box::new(LlmError::Stream("cut".into())), usage: usage(100, 10) };
    let run = h.run(vec![ok(script("t1", "return 1")), Err(failed)]);
    // The call failed, so the failure is the reason: exit 1, and no event that names another reason.
    assert_eq!(run.report.exit, Exit::Error);
    assert!(!run.events.iter().any(|e| matches!(e, Event::BudgetExceeded { .. })), "{:?}", run.events);
    let error = run.report.error.as_deref().unwrap();
    assert!(error.starts_with("stream error: cut"), "{error}");
    assert!(error.contains("also") && error.contains("150"), "the budget state is still reported: {error}");

    let summary = session_lines(&run.report).pop().unwrap();
    assert_eq!(summary["exit"], "error");
    assert_eq!(summary["budget_exceeded"], true);
    assert_eq!(summary["tokens_used"], 220);

    // Under the budget nothing is added.
    let h = Harness::new();
    let run = h.run(vec![Err(LlmError::Stream("cut".into()))]);
    assert_eq!(run.report.error.as_deref(), Some("stream error: cut"));
    let summary = session_lines(&run.report).pop().unwrap();
    assert_eq!(summary["budget_exceeded"], false);
}

#[test]
fn the_summary_says_whether_the_cost_is_known() {
    let h = Harness::new();
    let summary = session_lines(&h.run(vec![ok(done("a"))]).report).pop().unwrap();
    assert_eq!(summary["cost_known"], true);
    assert!(summary["cost_usd"].is_number());

    let mut h = Harness::new();
    h.config.model.use_ = "anthropic/claude-unpriced".into();
    let summary = session_lines(&h.run(vec![ok(done("a"))]).report).pop().unwrap();
    assert_eq!(summary["cost_known"], false);
    assert!(summary["cost_usd"].is_null());
}

#[test]
fn session_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new();
    let run = h.run(vec![ok(done("a"))]);
    let path = run.report.session_path.unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
}

#[test]
fn an_unusable_audit_log_is_reported_once_and_the_task_still_runs() {
    let h = Harness::new();
    // A directory where the log file belongs: logging is off for the run, calls still work.
    fs::create_dir_all(h.path().join(".ader/audit.jsonl")).unwrap();
    let code = "await tools.fs.write({ path: 'a.txt', content: 'x' }); text('ok');";
    let run = h.run(vec![ok(script("t1", code)), ok(script("t2", code)), ok(done("done"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    let warnings: Vec<&String> = run
        .events
        .iter()
        .filter_map(|e| match e {
            Event::SessionError(m) if m.contains("audit log") => Some(m),
            _ => None,
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{:?}", run.events);
}

#[test]
fn scripts_of_one_task_share_a_spill_allowance_that_resets_per_task() {
    let mut h = Harness::new();
    h.spill_allowance = Some(150_000);
    let replies = || {
        vec![
            ok(script("t1", BIG_OUTPUT)),
            ok(script("t2", BIG_OUTPUT)),
            ok(script("t3", BIG_OUTPUT)),
            ok(done("ok")),
        ]
    };
    let run = h.run(replies());
    let note = |run: &Run, turn: usize| last_tool_results(&run.requests[turn])[0].1.to_owned();
    assert!(note(&run, 1).contains("Full output: .ader/tmp/"), "{}", note(&run, 1));
    assert!(note(&run, 2).contains("First 50000 bytes kept in .ader/tmp/"), "{}", note(&run, 2));
    assert!(note(&run, 3).ends_with("The full output could not be kept."), "{}", note(&run, 3));

    let run = h.run(replies());
    assert!(note(&run, 1).contains("Full output: .ader/tmp/"), "{}", note(&run, 1));
}

/// Writes at most 16384 tokens at once.
const SHORT_MODEL: &str = "short-model";

/// A provider with its own price table: only `priced-model` has a price.
struct Priced(Fake);

impl Provider for Priced {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        self.0.send(req, cancel, on_event)
    }

    fn price(&self, model: &str, usage: &Usage) -> Option<f64> {
        (model == "priced-model").then_some(usage.input as f64 * 0.001)
    }

    fn answer_limit(&self, model: &str, wanted: u32) -> u32 {
        if model == SHORT_MODEL {
            wanted.min(16_384)
        } else {
            wanted
        }
    }
}

fn run_priced(model: &str, replies: Vec<Result<Response, LlmError>>) -> (Report, Vec<Value>) {
    let h = Harness::new();
    let mut config = h.config.clone();
    config.model.use_ = format!("openai/{model}");
    let fake = Fake { replies: Mutex::new(replies.into()), seen: Arc::default(), delta_chars: None };
    let agent = Agent::new(Box::new(Priced(fake)), Box::new(QuickJs));
    let task = Task { prompt: "do the task", project_root: h.path(), config: &config, session: true };
    let report = agent.run(&task, &AtomicBool::new(false), &mut |_| {});
    let lines = session_lines(&report);
    (report, lines)
}

fn unknown(mut r: Response, known: ader_llm::UsageKnown, cost: Option<f64>) -> Result<Response, LlmError> {
    r.known = known;
    r.reported_cost_usd = cost;
    Ok(r)
}

#[test]
fn unreported_usage_is_null_in_the_log_and_unknown_in_the_report() {
    let none = ader_llm::UsageKnown::NONE;
    let (report, lines) = run_priced("local-model", vec![unknown(done("x"), none, None)]);
    let assistant = lines.iter().find(|l| l["type"] == "assistant").unwrap();
    assert_eq!(
        assistant["usage"],
        json!({"input": null, "output": null, "cache_read": null, "cache_write": null})
    );
    assert_eq!(assistant["cost_usd"], Value::Null);
    assert_eq!(assistant["cache_hit_rate"], Value::Null);
    let summary = lines.iter().find(|l| l["type"] == "summary").unwrap();
    assert_eq!(summary["usage"]["input"], Value::Null);
    assert_eq!(summary["cost_usd"], Value::Null);
    assert_eq!(summary["cost_known"], false);
    assert_eq!(report.usage_known, none);
    assert_eq!((report.cost_usd, report.cache_hit_rate), (None, None));
    assert_eq!(lines[0]["provider"], "openai");
}

#[test]
fn cache_fields_the_provider_does_not_report_stay_null_while_the_rest_is_counted() {
    // OpenAI style: tokens and cache reads, no cache writes.
    let known = ader_llm::UsageKnown { input: true, output: true, cache_read: true, cache_write: false };
    let u = Usage { input: 100, output: 10, cache_read: 900, cache_write: 0 };
    let (report, lines) =
        run_priced("local-model", vec![unknown(response("x", vec![], StopReason::EndTurn, u), known, None)]);
    let assistant = lines.iter().find(|l| l["type"] == "assistant").unwrap();
    assert_eq!(
        assistant["usage"],
        json!({"input": 100, "output": 10, "cache_read": 900, "cache_write": null})
    );
    assert!((assistant["cache_hit_rate"].as_f64().unwrap() - 0.9).abs() < 1e-9);
    assert!((report.cache_hit_rate.unwrap() - 0.9).abs() < 1e-9);
}

/// As `Priced`, but its price cannot be bounded without the cache writes (a provider that reports
/// and charges for them).
struct PricedNeedingWrites(Priced);

impl Provider for PricedNeedingWrites {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        self.0.send(req, cancel, on_event)
    }

    fn price(&self, model: &str, usage: &Usage) -> Option<f64> {
        self.0.price(model, usage)
    }

    fn price_inputs(&self) -> ader_llm::UsageKnown {
        ader_llm::UsageKnown { cache_read: false, ..ader_llm::UsageKnown::ALL }
    }
}

#[test]
fn a_price_needs_the_counts_it_cannot_be_bounded_without() {
    let known = |input, output, cache_read, cache_write| ader_llm::UsageKnown {
        input,
        output,
        cache_read,
        cache_write,
    };
    // Absent cache counts are priced as no cache tokens (Anthropic's convention; for an
    // OpenAI-compatible server the whole prompt is priced as uncached input): the call has a cost.
    for k in [known(true, true, false, false), known(true, true, true, false), known(true, true, false, true)]
    {
        assert_eq!(
            run_priced("priced-model", vec![unknown(done("x"), k, None)]).0.cost_usd,
            Some(0.1),
            "{k:?}"
        );
    }
    // Input or output missing: the table price is unknown.
    for k in [known(false, true, true, true), known(true, false, true, true)] {
        assert_eq!(run_priced("priced-model", vec![unknown(done("x"), k, None)]).0.cost_usd, None, "{k:?}");
    }
    // A provider that cannot bound its price without the cache writes stays unknown without them.
    let run = |k| {
        let h = Harness::new();
        let mut config = h.config.clone();
        config.model.use_ = "openai/priced-model".into();
        let fake = Fake {
            replies: Mutex::new(vec![unknown(done("x"), k, None)].into()),
            seen: Arc::default(),
            delta_chars: None,
        };
        let agent = Agent::new(Box::new(PricedNeedingWrites(Priced(fake))), Box::new(QuickJs));
        let task = Task { prompt: "go", project_root: h.path(), config: &config, session: true };
        agent.run(&task, &AtomicBool::new(false), &mut |_| {}).cost_usd
    };
    assert_eq!(run(known(true, true, true, false)), None);
    assert!(run(known(true, true, false, true)).is_some());
}

#[test]
fn cost_comes_from_the_price_table_then_from_the_provider() {
    // A reported cost never lowers the bill below the table price: the larger of the two is booked.
    let (report, lines) =
        run_priced("priced-model", vec![unknown(done("x"), ader_llm::UsageKnown::ALL, Some(0.01))]);
    assert_eq!(report.cost_usd, Some(0.1));
    assert_eq!(lines.iter().find(|l| l["type"] == "assistant").unwrap()["cost_usd"], 0.1);
    let (report, _) =
        run_priced("priced-model", vec![unknown(done("x"), ader_llm::UsageKnown::ALL, Some(9.0))]);
    assert_eq!(report.cost_usd, Some(9.0));
    // No table price: the reported cost, summed over the turns.
    let replies = vec![
        unknown(script("t1", "return 1"), ader_llm::UsageKnown::ALL, Some(0.25)),
        unknown(done("x"), ader_llm::UsageKnown::ALL, Some(0.5)),
    ];
    let (report, lines) = run_priced("other-model", replies);
    assert_eq!(report.cost_usd, Some(0.75));
    assert_eq!(lines.iter().find(|l| l["type"] == "summary").unwrap()["cost_known"], true);
    // One turn without a reported cost makes the total unknown rather than understated.
    let replies = vec![
        unknown(script("t1", "return 1"), ader_llm::UsageKnown::ALL, Some(0.25)),
        unknown(done("x"), ader_llm::UsageKnown::ALL, None),
    ];
    assert_eq!(run_priced("other-model", replies).0.cost_usd, None);
}

fn haiku_call(tool: Option<&str>) -> Response {
    let u = Usage { input: 60_000, output: 50, cache_read: 0, cache_write: 0 };
    match tool {
        Some(id) => {
            response("", vec![tool_use(id, "codemode", json!({"code": "return 1"}))], StopReason::ToolUse, u)
        }
        None => response("end", vec![], StopReason::EndTurn, u),
    }
}

#[test]
fn the_task_cost_is_the_sum_of_the_calls_priced_one_by_one() {
    // Haiku 5.5 prices a call up to a 100K-token prompt at $0.10 / $0.50 per million. Two calls of
    // 60,000 input and 50 output tokens cost $0.006025 each; priced as one call of 120,000 prompt
    // tokens they would fall into the $0.50 / $2.50 tier and cost $0.06025.
    let h = Harness::new();
    let run = h.run(vec![ok(haiku_call(Some("t1"))), ok(haiku_call(None))]);
    let turn_costs: Vec<f64> = run
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Turn { cost_usd, .. } => *cost_usd,
            _ => None,
        })
        .collect();
    assert_eq!(turn_costs.len(), 2);
    assert!((turn_costs[0] - 0.006025).abs() < 1e-12, "{turn_costs:?}");
    let total = run.report.cost_usd.unwrap();
    assert!((total - 0.01205).abs() < 1e-12, "{total}");
    let lines = session_lines(&run.report);
    let summary = lines.iter().find(|l| l["type"] == "summary").unwrap();
    assert!((summary["cost_usd"].as_f64().unwrap() - 0.01205).abs() < 1e-12);
    assert_eq!((summary["calls"].clone(), summary["cost_unknown_calls"].clone()), (json!(2), json!(0)));
    let per_call: Vec<f64> =
        lines.iter().filter(|l| l["type"] == "assistant").map(|l| l["cost_usd"].as_f64().unwrap()).collect();
    assert_eq!(per_call.len(), 2);
}

fn billed_error(usage: Usage, cost: Option<f64>) -> LlmError {
    LlmError::Billed {
        error: Box::new(LlmError::Stream("cut".into())),
        billing: ader_llm::Billing {
            usage,
            known: ader_llm::UsageKnown::ALL,
            reported_cost_usd: cost,
            total_tokens: None,
            cache_write_5m: 0,
        },
    }
}

/// `value` as JSON text with every object's keys in reverse order. Parsing it back gives the
/// schema as a server that writes its keys in another order would send it. serde_json keeps
/// parsed keys sorted unless its `preserve_order` feature is on somewhere in the build; the
/// renderers sort explicitly, so the result is the same either way.
fn written_backwards(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let members: Vec<_> = map
                .iter()
                .rev()
                .map(|(k, v)| format!("{}:{}", Value::from(k.as_str()), written_backwards(v)))
                .collect();
            format!("{{{}}}", members.join(","))
        }
        Value::Array(items) => {
            format!("[{}]", items.iter().map(written_backwards).collect::<Vec<_>>().join(","))
        }
        other => other.to_string(),
    }
}

fn reparsed(value: &Value) -> Value {
    serde_json::from_str(&written_backwards(value)).unwrap()
}

fn github_schema(i: usize) -> Value {
    json!({
        "type": "object",
        "properties": {
            "zeta": {"type": "integer", "minimum": 1, "description": "Last"},
            "alpha": {"$ref": "#/$defs/Item"},
            "mode": {"enum": ["a", "b", i.to_string()]},
        },
        "required": ["alpha"],
        "$defs": {"Item": {"type": "object", "properties": {"id": {"type": "string"}, "n": {"type": "number"}}}}
    })
}

/// Built-ins plus twelve MCP tools; `shuffled` registers them in reverse order with every schema
/// written in the opposite key order.
fn catalog_with_mcp(shuffled: bool) -> Arc<ToolCatalog> {
    let mut tools: Vec<_> = (0..12)
        .map(|i| {
            let schema = if shuffled { reparsed(&github_schema(i)) } else { github_schema(i) };
            ToolEntry::new(
                &["mcp", if i % 2 == 0 { "github" } else { "dev-radius" }],
                &format!("tool_{i}"),
                Source::Mcp,
            )
            .description(&format!("Does thing {i}."))
            .input_schema(schema.clone())
            .output_schema(schema)
        })
        .collect();
    if shuffled {
        tools.reverse();
    }
    let mut builder = CatalogBuilder::with_builtins();
    builder.add_namespace(NamespaceInfo::new(&["mcp", "github"]).description("GitHub"));
    for tool in tools {
        builder.add_tool(tool);
    }
    Arc::new(builder.build().unwrap())
}

#[test]
fn the_prefix_is_byte_identical_for_shuffled_registration_and_permuted_schema_keys() {
    let (a, b) = (catalog_with_mcp(false), catalog_with_mcp(true));
    // Not vacuous: the shuffled catalog was fed schemas written in the opposite key order.
    let schema = github_schema(0);
    assert_ne!(written_backwards(&schema), schema.to_string());
    for declaration_tokens in [0, 100, 1200, 50_000] {
        let mut config = Config::default();
        config.budget.declaration_tokens = declaration_tokens;
        let (a, b) = (a.sanitized(&Redactor::default()).unwrap(), b.sanitized(&Redactor::default()).unwrap());
        let (pa, pb) = (Prefix::with_catalog(&config, &a), Prefix::with_catalog(&config, &b));
        assert_eq!(pa.system, pb.system, "budget {declaration_tokens}");
        assert_eq!(pa.tool, pb.tool);
        assert_eq!(pa.hash, pb.hash, "budget {declaration_tokens}");
        assert_eq!(pa.hash.len(), 64);
    }
    // A different tool set is a different prefix.
    let a = a.sanitized(&Redactor::default()).unwrap();
    assert_ne!(Prefix::with_catalog(&Config::default(), &a).hash, Prefix::new(&Config::default()).hash);
}

struct Echo;

impl ToolProvider for Echo {
    fn project_access(&self, _tool: &ToolEntry) -> ProjectAccess {
        ProjectAccess::None
    }

    fn policy(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn truncate(&self, _tool: &ToolEntry) -> &'static [ader_tools::TruncateField<'static>] {
        &[]
    }

    fn call(&self, tool: &ToolEntry, args: &Value, _ctx: &CallContext<'_>) -> Result<Value, HostError> {
        Ok(json!({"tool": tool.id(), "args": args}))
    }
}

#[test]
fn a_billed_failed_call_has_its_own_record_and_cost() {
    let h = Harness::new();
    let failed = Usage { input: 1_000, output: 10, cache_read: 0, cache_write: 0 };
    let run = h.run(vec![ok(haiku_call(Some("t1"))), Err(billed_error(failed, None))]);
    assert_eq!(run.report.exit, Exit::Error);
    let lines = session_lines(&run.report);
    let record = lines.iter().find(|l| l["type"] == "failed_call").unwrap();
    assert_eq!(record["usage"], json!({"input": 1000, "output": 10, "cache_read": 0, "cache_write": 0}));
    // 1000 * 0.10 + 10 * 0.50 per million.
    assert!((record["cost_usd"].as_f64().unwrap() - 0.000105).abs() < 1e-12, "{record}");
    let summary = lines.iter().find(|l| l["type"] == "summary").unwrap();
    assert_eq!(summary["calls"], 2);
    assert!((summary["cost_usd"].as_f64().unwrap() - (0.006025 + 0.000105)).abs() < 1e-12);
    assert_eq!(run.report.usage.input, 61_000);
}

#[test]
fn a_billed_call_of_unknown_cost_makes_the_total_unknown_and_is_counted() {
    let (report, lines) = run_priced(
        "other-model",
        vec![
            unknown(script("t1", "return 1"), ader_llm::UsageKnown::ALL, Some(0.25)),
            Err(billed_error(Usage { input: 5, output: 1, cache_read: 0, cache_write: 0 }, None)),
        ],
    );
    assert_eq!(report.cost_usd, None);
    let summary = lines.iter().find(|l| l["type"] == "summary").unwrap();
    assert_eq!(
        (summary["cost_known"].clone(), summary["cost_unknown_calls"].clone()),
        (json!(false), json!(1))
    );
    assert_eq!(lines.iter().find(|l| l["type"] == "failed_call").unwrap()["cost_usd"], Value::Null);
}

#[test]
fn unknown_usage_stops_before_the_next_script_and_keeps_the_measurements_null() {
    let mut h = Harness::new();
    h.config.budget.tokens = 1;
    let none = ader_llm::UsageKnown::NONE;
    // Four scripts are on offer; only the first call may happen, and no script may run.
    let replies = (0..4).map(|i| unknown(script(&format!("t{i}"), "return 1"), none, None)).collect();
    let run = h.run(replies);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    assert_eq!((run.report.turns, run.report.scripts), (1, 0));
    assert_eq!(run.requests.len(), 1);
    let error = run.report.error.clone().unwrap();
    assert!(error.contains("token usage is unknown") && error.contains("cannot be enforced"), "{error}");
    let summary = session_lines(&run.report).into_iter().find(|l| l["type"] == "summary").unwrap();
    assert_eq!(summary["usage"]["input"], Value::Null);
    assert_eq!(
        (summary["exit"].clone(), summary["unmetered_calls"].clone()),
        (json!("budget_exceeded"), json!(1))
    );
    // A final answer needs no further call and is delivered.
    let run = h.run(vec![unknown(done("fine"), none, None)]);
    assert_eq!((run.report.exit, run.report.final_text.as_str()), (Exit::Ok, "fine"));
}

fn unmetered_attempt() -> ader_llm::Billing {
    ader_llm::Billing {
        usage: Usage::default(),
        known: ader_llm::UsageKnown::NONE,
        reported_cost_usd: None,
        total_tokens: None,
        cache_write_5m: 0,
    }
}

#[test]
fn an_unmetered_earlier_attempt_stops_the_task_before_its_tools_run() {
    let mut h = Harness::new();
    h.config.budget.tokens = 1_000_000;
    let mut first = script("t1", "return 1");
    first.earlier_attempts = vec![ader_llm::Billing::anthropic(usage(10, 1)), unmetered_attempt()];
    let run = h.run(vec![ok(first), ok(done("x"))]);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    assert_eq!((run.report.turns, run.report.scripts, run.requests.len()), (1, 0, 1));
    let error = run.report.error.clone().unwrap();
    assert!(error.contains("token usage is unknown"), "{error}");
    // Everything billed stays booked: both attempts and the answered call.
    let lines = session_lines(&run.report);
    assert_eq!(lines.iter().filter(|l| l["type"] == "failed_call").count(), 2);
    let summary = lines.iter().find(|l| l["type"] == "summary").unwrap();
    assert_eq!(summary["unmetered_calls"], 1);
    // A final answer is still delivered, and metered earlier attempts leave the run alone.
    let mut answer = done("fine");
    answer.earlier_attempts = vec![unmetered_attempt()];
    let run = h.run(vec![ok(answer)]);
    assert_eq!((run.report.exit, run.report.final_text.as_str()), (Exit::Ok, "fine"));
    let mut metered = script("t1", "return 1");
    metered.earlier_attempts = vec![ader_llm::Billing::anthropic(usage(10, 1))];
    let run = h.run(vec![ok(metered), ok(done("x"))]);
    assert_eq!((run.report.exit, run.report.scripts), (Exit::Ok, 1));
}

#[test]
fn a_total_below_the_reported_parts_does_not_get_a_tool_turn_under_the_budget() {
    let mut h = Harness::new();
    h.config.budget.tokens = 75;
    let known = ader_llm::UsageKnown { input: true, ..ader_llm::UsageKnown::NONE };
    for total in [50, 0] {
        let mut first = script("t1", "return 1");
        first.usage = Usage { input: 100, ..Usage::default() };
        first.total_tokens = Some(total);
        let run = h.run(vec![unknown(first, known, None), ok(done("x"))]);
        assert_eq!((run.report.exit, run.report.scripts), (Exit::BudgetExceeded, 0), "total {total}");
    }
}

#[test]
fn a_provider_total_counts_against_the_budget_when_the_parts_are_missing() {
    let mut h = Harness::new();
    h.config.budget.tokens = 100;
    let mut first = script("t1", "return 1");
    first.total_tokens = Some(150);
    let run = h.run(vec![unknown(first, ader_llm::UsageKnown::NONE, None), ok(done("x"))]);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    assert_eq!(run.report.scripts, 0);
    let summary = session_lines(&run.report).into_iter().find(|l| l["type"] == "summary").unwrap();
    assert_eq!(
        (summary["tokens_used"].clone(), summary["budget_exceeded"].clone()),
        (json!(150), json!(true))
    );
    // Under the limit the task goes on, and the usage fields stay null.
    h.config.budget.tokens = 1000;
    let mut first = script("t1", "return 1");
    first.total_tokens = Some(150);
    let run = h.run(vec![unknown(first, ader_llm::UsageKnown::NONE, None), ok(done("x"))]);
    assert_eq!((run.report.exit, run.report.scripts), (Exit::Ok, 1));
}

#[test]
fn billed_attempts_that_were_retried_are_booked_with_the_call() {
    let h = Harness::new();
    let mut answered = done("fine");
    answered.earlier_attempts = vec![ader_llm::Billing::anthropic(usage(1000, 110)); 2];
    let run = h.run(vec![ok(answered)]);
    let lines = session_lines(&run.report);
    assert_eq!(lines.iter().filter(|l| l["type"] == "failed_call").count(), 2);
    let summary = lines.iter().find(|l| l["type"] == "summary").unwrap();
    assert_eq!(summary["calls"], 3);
    assert_eq!(summary["tokens_used"], 2220 + usage_total(&answered_usage()));
    assert_eq!(run.report.usage.input, 2000 + answered_usage().input);
}

fn answered_usage() -> Usage {
    done("x").usage
}

fn usage_total(u: &Usage) -> u64 {
    u.input + u.output + u.cache_read + u.cache_write
}

#[test]
fn billed_attempts_of_a_retryable_failure_that_use_up_the_budget_end_the_task_as_budget_exceeded() {
    let mut h = Harness::new();
    h.config.budget.tokens = 1500;
    let attempt = ader_llm::Billing::anthropic(usage(1000, 110));
    let failed = LlmError::Overloaded { status: 529 }.with_earlier(vec![attempt, attempt]);
    let run = h.run(vec![Err(failed)]);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    let lines = session_lines(&run.report);
    assert_eq!(lines.iter().filter(|l| l["type"] == "failed_call").count(), 2);
    let summary = lines.iter().find(|l| l["type"] == "summary").unwrap();
    assert_eq!(summary["tokens_used"], 2220);
}

#[test]
fn the_request_tells_the_provider_what_budget_is_left() {
    let mut h = Harness::new();
    h.config.budget.tokens = 5000;
    let run = h.run(vec![ok(script("t1", "return 1")), ok(done("x"))]);
    assert_eq!(run.requests[0].token_allowance, Some(5000));
    let used = usage_total(&script("t1", "return 1").usage);
    assert_eq!(run.requests[1].token_allowance, Some(5000 - used));
}

#[test]
fn an_extra_namespace_is_in_the_prefix_discoverable_and_callable_without_changing_the_prefix() {
    let mut h = Harness::new();
    h.config.budget.declaration_tokens = 0;
    let catalog = catalog_with_mcp(false);
    h.tools = Some((catalog.clone(), Arc::new(Echo)));
    let prefix = Prefix::with_catalog(&h.config, &catalog.sanitized(&Redactor::default()).unwrap());
    assert!(prefix.system[0].text.contains("mcp.dev_radius.tool_1"));
    let code = "return [Object.keys(tools.mcp), await tools.mcp.dev_radius.tool_1({ alpha: { id: 'x' } }), \
                await api({ query: 'thing 4', limit: 1 }), await api('dev-radius').then(t => t.includes('tools.mcp.dev_radius.tool_3('))]";
    let run = h.run(vec![ok(script("t1", code)), ok(done("ok"))]);
    assert_eq!(run.report.scripts_failed, 0, "{:?}", run.report);
    for request in &run.requests {
        assert_eq!(request.system, prefix.system);
        assert_eq!(request.tool, prefix.tool);
    }
    let output = last_tool_results(&run.requests[1])[0].1;
    let (_, json) = output.split_once('\n').unwrap();
    let result: Value = serde_json::from_str(json).unwrap();
    assert_eq!(result[0], json!(["dev_radius", "github"]));
    assert_eq!(result[1], json!({"tool": "mcp.dev_radius.tool_1", "args": {"alpha": {"id": "x"}}}));
    assert!(result[2].as_str().unwrap().contains("tools.mcp.github.tool_4("));
    assert_eq!(result[3], true);
}

const LEAK: &str = "sk-leak-secret-value-123";

struct Leaky;

impl ToolProvider for Leaky {
    fn project_access(&self, _tool: &ToolEntry) -> ProjectAccess {
        ProjectAccess::None
    }

    fn policy(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn truncate(&self, _tool: &ToolEntry) -> &'static [ader_tools::TruncateField<'static>] {
        &[]
    }

    fn call(&self, _tool: &ToolEntry, args: &Value, _ctx: &CallContext<'_>) -> Result<Value, HostError> {
        match args["mode"].as_str() {
            Some("keys") => Ok(json!({"data": {LEAK: 1, "list": [{(format!("x-{LEAK}")): 2}]}})),
            Some("error") => {
                let mut err = HostError::new(format!("failed with {LEAK}"));
                err.name = format!("Err{LEAK}");
                err.fields.insert(LEAK.into(), json!(1));
                err.fields.insert("nested".into(), json!({(format!("k-{LEAK}")): LEAK}));
                Err(err)
            }
            Some("panic") => panic!("payload {LEAK}"),
            _ => Ok(json!({})),
        }
    }
}

fn leaky_harness() -> Harness {
    let mut h = Harness::new();
    let mut builder = CatalogBuilder::with_builtins();
    builder.add_tool(ToolEntry::new(&["mcp", "srv"], "go", Source::Mcp).description("Go."));
    h.tools = Some((Arc::new(builder.build().unwrap()), Arc::new(Leaky)));
    h.redactor = Some(Redactor::new([LEAK.to_owned()]));
    h
}

fn tool_output(run: &Run) -> &str {
    last_tool_results(&run.requests[1])[0].1
}

#[test]
fn provider_secrets_in_keys_error_names_and_panics_never_reach_the_script() {
    let h = leaky_harness();
    let code = r#"
        const seen = {};
        seen.keys = await tools.mcp.srv.go({ mode: 'keys' });
        for (const mode of ['error', 'panic']) {
          try { await tools.mcp.srv.go({ mode }); }
          catch (e) { seen[mode] = { name: e.name, message: e.message, own: Object.keys(e), json: JSON.stringify(e), stack: String(e.stack) }; }
        }
        return seen;
    "#;
    let run = h.run(vec![ok(script("t1", code)), ok(done("ok"))]);
    assert_eq!(run.report.scripts_failed, 0, "{:?}", run.report);
    let output = tool_output(&run);
    assert!(!output.contains(LEAK), "{output}");
    let (_, json) = output.split_once('\n').unwrap();
    let seen: Value = serde_json::from_str(json).unwrap();
    assert_eq!(seen["keys"], json!({"data": {"[redacted]": 1, "list": [{"x-[redacted]": 2}]}}));
    assert_eq!(seen["error"]["name"], "Err[redacted]");
    assert!(seen["error"]["own"].as_array().unwrap().contains(&json!("[redacted]")));
    // A panic is an error of the call that names the function and nothing the function knew.
    assert_eq!(
        seen["panic"]["message"],
        "host function `mcp.srv.go` panicked; its tool provider is disabled for this task"
    );
    // ... and it is in the audit log like any other call.
    let audit = fs::read_to_string(h.path().join(".ader/audit.jsonl")).unwrap();
    assert!(!audit.contains(LEAK), "{audit}");
    let lines: Vec<Value> = audit.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2]["function"], "mcp.srv.go");
    assert_eq!(lines[2]["outcome"], "error");
}

#[test]
fn secrets_in_catalog_metadata_never_reach_the_prompt_the_hash_or_the_session() {
    let mut h = Harness::new();
    let mut builder = CatalogBuilder::with_builtins();
    builder.add_namespace(NamespaceInfo::new(&["mcp", "srv"]).instructions(&format!("token {LEAK}")));
    builder.add_tool(
        ToolEntry::new(&["mcp", "srv"], "go", Source::Mcp)
            .description(&format!("Uses {LEAK}."))
            .input_schema(
                json!({"type": "object", "properties": {"mode": {"enum": ["a", LEAK], "default": LEAK}}}),
            ),
    );
    h.config.budget.declaration_tokens = 100_000;
    h.tools = Some((Arc::new(builder.build().unwrap()), Arc::new(Leaky)));
    h.redactor = Some(Redactor::new([LEAK.to_owned()]));
    let run = h.run(vec![ok(script("t1", "return await api('mcp.srv')")), ok(done("ok"))]);
    assert_eq!(run.report.scripts_failed, 0, "{:?}", run.report);
    for request in &run.requests {
        let sent = format!("{:?}{:?}", request.system, request.tool);
        assert!(!sent.contains(LEAK), "{sent}");
        assert!(sent.contains("tools.mcp.srv.go") || sent.contains("go("));
    }
    assert!(!tool_output(&run).contains(LEAK));
    let session = fs::read_dir(h.path().join(".ader/sessions")).unwrap().next().unwrap().unwrap().path();
    assert!(!fs::read_to_string(session).unwrap().contains(LEAK));
}

#[test]
fn a_tool_name_that_contains_a_secret_stops_the_task_before_any_request() {
    let mut h = leaky_harness();
    let mut builder = CatalogBuilder::with_builtins();
    builder.add_tool(ToolEntry::new(&["mcp", &format!("srv-{LEAK}")], "go", Source::Mcp));
    h.tools = Some((Arc::new(builder.build().unwrap()), Arc::new(Leaky)));
    let run = h.run(vec![ok(done("never"))]);
    assert_eq!(run.report.exit, Exit::Error);
    assert!(run.requests.is_empty());
    let error = run.report.error.unwrap();
    assert!(error.contains("known secret") && !error.contains(LEAK), "{error}");
}

#[test]
fn exact_identifiers_win_over_lookalikes_in_every_lookup_form() {
    let mut h = Harness::new();
    let mut builder = CatalogBuilder::with_builtins();
    for (ns, name) in [
        (&["mcp", "Foo"][..], "one"),
        (&["mcp", "foo"], "two"),
        (&["FS"], "wrong"),
        (&["mcp", "fs"], "other"),
        (&[], "fs__read"),
    ] {
        builder.add_tool(ToolEntry::new(ns, name, Source::Mcp).description(&format!("{name}.")));
    }
    h.tools = Some((Arc::new(builder.build().unwrap()), Arc::new(Leaky)));
    let code = r#"return [
        await api('mcp.foo'),
        await api('fs'),
        await api('fs.read'),
        await api({ namespace: 'fs' }),
        await api({ query: 'read', namespace: 'fs' }),
        await api('Mcp.FOO'),
    ]"#;
    let run = h.run(vec![ok(script("t1", code)), ok(done("ok"))]);
    assert_eq!(run.report.scripts_failed, 0, "{:?}", run.report);
    let (_, json) = tool_output(&run).split_once('\n').unwrap();
    let r: Vec<String> = serde_json::from_str::<Vec<String>>(json).unwrap();
    assert!(r[0].contains("tools.mcp.foo.two(") && !r[0].contains("tools.mcp.Foo.one("), "{}", r[0]);
    assert!(r[1].contains("tools.fs.write(") && !r[1].contains("FS.wrong"), "{}", r[1]);
    assert!(r[2].contains("tools.fs.read(") && !r[2].contains("fs__read"), "{}", r[2]);
    assert!(
        r[3].contains("tools.fs.write(") && !r[3].contains("FS.wrong") && !r[3].contains("mcp.fs"),
        "{}",
        r[3]
    );
    assert!(
        !r[4].contains("FS.wrong") && !r[4].contains("mcp.fs") && r[4].contains("tools.fs.read("),
        "{}",
        r[4]
    );
    // Nothing matches exactly: the loose reading still finds what was meant, all of it.
    assert!(r[5].contains("tools.mcp.foo.two(") && r[5].contains("tools.mcp.Foo.one("), "{}", r[5]);
}

#[test]
fn a_task_cancelled_before_it_starts_skips_the_catalog_work() {
    // A catalog the secrets refuse is an error for a task that runs, but a cancelled task does
    // not prepare the catalog at all.
    let mut h = Harness::new();
    let mut builder = CatalogBuilder::with_builtins();
    builder.add_tool(ToolEntry::new(&["mcp", "srv"], "leak-topsecret-value", Source::Mcp));
    h.tools = Some((Arc::new(builder.build().unwrap()), Arc::new(Leaky)));
    h.redactor = Some(Redactor::new(["leak-topsecret-value".to_owned()]));
    let r = h.run_with(task_of(1), &AtomicBool::new(false), false);
    assert_eq!(r.report.exit, Exit::Error);
    let r = h.run_with(task_of(1), &AtomicBool::new(true), false);
    assert_eq!((r.report.exit, r.requests.len()), (Exit::Cancelled, 0));
}

#[test]
fn a_secret_at_the_cut_of_a_plain_catalogs_text_never_reaches_the_prompt() {
    // The plain build does not know the task's secret, so it must not cut before the agent
    // replaces it: a cut inside the secret would leave its start in the prompt.
    let secret = "SECRET-TOKEN-VALUE-0123456789";
    let mut h = Harness::new();
    h.config.budget.declaration_tokens = 100_000;
    let mut builder = CatalogBuilder::with_builtins();
    builder.add_tool(ToolEntry::new(&["mcp", "srv"], "go", Source::Mcp).description(&format!(
        "{}{secret}{}",
        "x".repeat(4_060),
        "y".repeat(100)
    )));
    h.tools = Some((Arc::new(builder.build().unwrap()), Arc::new(Leaky)));
    h.redactor = Some(Redactor::new([secret.to_owned()]));
    let run = h.run(vec![ok(done("ok"))]);
    let prompt: String = run.requests[0].system.iter().map(|b| b.text.as_str()).collect();
    assert!(prompt.contains("xxxx[redacted]"), "the description is in the prompt");
    assert!(!prompt.contains("SECRET-TOK"), "a fragment of the secret reached the prompt");
}

const KEY_ACTIVE: &str = "sk-active-0123456789";
const KEY_OTHER: &str = "or-other-9876543210";

/// A harness whose redactor knows two provider credentials, as ader does when both are set.
fn two_keys() -> Harness {
    let mut h = Harness::new();
    h.redactor = Some(Redactor::with_credentials([], [KEY_ACTIVE.to_owned(), KEY_OTHER.to_owned()]));
    h
}

fn everything(run: &Run, h: &Harness) -> String {
    let mut all = format!("{:?}{:?}", run.requests, run.events);
    all += &format!("{:?}", run.report);
    all += &fs::read_to_string(run.report.session_path.as_ref().unwrap()).unwrap();
    if let Ok(audit) = fs::read_to_string(h.path().join(".ader/audit.jsonl")) {
        all += &audit;
    }
    all
}

#[test]
fn a_credential_in_the_user_prompt_never_reaches_the_provider_or_the_logs() {
    let mut h = two_keys();
    h.prompt = format!("use {KEY_ACTIVE} and also {KEY_OTHER} please");
    let run = h.run(vec![ok(done("fine"))]);
    let Message::User { text, .. } = &run.requests[0].messages[0] else { panic!("first message") };
    assert_eq!(text, "use [redacted] and also [redacted] please");
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_ACTIVE) && !all.contains(KEY_OTHER), "{all}");
}

#[test]
fn a_tool_call_id_holding_a_credential_is_masked_the_same_way_in_the_call_and_its_result() {
    let h = two_keys();
    let id = format!("call_{KEY_OTHER}");
    let run = h.run(vec![ok(script(&id, "return 1")), ok(done("done"))]);
    assert_eq!(run.report.exit, Exit::Ok, "{:?}", run.report);
    let sent = run.requests[1].messages.clone();
    let call_id = sent
        .iter()
        .find_map(|m| match m {
            Message::Assistant { blocks } => blocks.iter().find_map(|b| b["id"].as_str().map(str::to_owned)),
            _ => None,
        })
        .expect("the replayed call");
    let result_id = last_tool_results(&run.requests[1])[0].0.to_owned();
    assert!(!call_id.contains(KEY_OTHER) && !result_id.contains(KEY_OTHER), "{call_id} {result_id}");
    assert_eq!(call_id, result_id, "the provider must be able to pair the result with its call");
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_OTHER), "{all}");
}

#[test]
fn every_word_ader_writes_into_a_session_record_is_shorter_than_a_credential_can_be() {
    // A credential is at least 16 bytes. The record types, field values that name a state and the
    // exits are ader's own words; one that a credential could equal would be rewritten by masking.
    let h = Harness::new();
    let run = h.run(vec![
        ok(script("t1", "return 1")),
        ok(script("t2", "throw new Error('boom')")),
        ok(done("done")),
    ]);
    let mut words = Vec::new();
    for line in session_lines(&run.report) {
        for key in ["type", "stop_reason", "exit", "engine"] {
            words.extend(line[key].as_str().map(str::to_owned));
        }
        for block in line["blocks"].as_array().into_iter().flatten() {
            words.extend(block["type"].as_str().map(str::to_owned));
        }
    }
    words.extend([Exit::Ok, Exit::Error, Exit::BudgetExceeded, Exit::Cancelled].map(|e| e.name().to_owned()));
    assert!(words.len() > 10, "{words:?}");
    for word in words {
        assert!(word.len() < ader_hooks::MIN_CREDENTIAL_BYTES, "{word}");
    }
}

#[test]
fn a_script_replayed_in_a_later_request_is_masked() {
    let h = two_keys();
    let code = format!("const k = '{KEY_OTHER}'; return 1");
    let run = h.run(vec![ok(script("t1", &code)), ok(done("done"))]);
    assert_eq!(run.report.exit, Exit::Ok, "{:?}", run.report);
    for req in &run.requests {
        let sent = format!("{:?}", req.messages);
        assert!(!sent.contains(KEY_OTHER), "{sent}");
    }
    assert!(format!("{:?}", run.requests[1].messages).contains("[redacted]"));
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_OTHER), "{all}");
}

#[test]
fn streamed_text_and_the_final_answer_mask_a_key_split_across_deltas() {
    let mut h = two_keys();
    h.delta_chars = Some(3);
    let text = format!("The key is {KEY_ACTIVE}, and {KEY_OTHER} too.");
    let run = h.run(vec![ok(done(&text))]);
    let deltas: Vec<&str> = run
        .events
        .iter()
        .filter_map(|e| if let Event::TextDelta(t) = e { Some(t.as_str()) } else { None })
        .collect();
    assert_eq!(deltas.concat(), "The key is [redacted], and [redacted] too.");
    for d in &deltas {
        assert!(!d.contains("sk-active") && !d.contains("or-other"), "{d}");
    }
    assert_eq!(run.report.final_text, "The key is [redacted], and [redacted] too.");
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_ACTIVE) && !all.contains(KEY_OTHER), "{all}");
}

#[test]
fn a_provider_error_echoing_another_providers_key_is_masked_in_the_report_and_the_log() {
    let h = two_keys();
    let run = h.run(vec![Err(LlmError::Stream(format!("upstream said: bad token {KEY_OTHER}")))]);
    assert_eq!(run.report.exit, Exit::Error);
    let error = run.report.error.as_deref().unwrap();
    assert!(error.contains("[redacted]") && !error.contains(KEY_OTHER), "{error}");
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_OTHER), "{all}");
}

#[test]
fn script_events_and_the_budget_text_are_masked() {
    let mut h = two_keys();
    h.config.budget.tokens = 50;
    let code = format!("throw new Error('{KEY_OTHER}')");
    let run = h.run(vec![ok(response(
        &format!("last words {KEY_ACTIVE}"),
        vec![tool_use("t1", "codemode", json!({ "code": code }))],
        StopReason::ToolUse,
        usage(100, 10),
    ))]);
    assert_eq!(run.report.exit, Exit::BudgetExceeded);
    assert!(!run.report.final_text.contains(KEY_ACTIVE), "{}", run.report.final_text);
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_ACTIVE) && !all.contains(KEY_OTHER), "{all}");
    // A script that ran: its start, host calls and end events.
    let h = two_keys();
    let code = format!("await tools.fs.read({{ path: '{KEY_OTHER}.txt' }})");
    let run = h.run(vec![ok(script("t1", &code)), ok(done("done"))]);
    assert!(run.events.iter().any(|e| matches!(e, Event::ScriptFinished { .. })));
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_OTHER), "{all}");
}

// ---- round 3: one rule at the sinks ----

#[test]
fn a_credential_in_the_model_id_or_an_allowed_path_reaches_no_request() {
    let mut h = two_keys();
    h.config.model.use_ = format!("anthropic/claude-{KEY_OTHER}");
    h.config.allow.read = vec![format!("docs-{KEY_ACTIVE}")];
    let run = h.run(vec![ok(done("fine"))]);
    let sent = format!("{:?}", run.requests);
    assert!(!sent.contains(KEY_ACTIVE) && !sent.contains(KEY_OTHER), "{sent}");
    assert!(sent.contains("docs-[redacted]"), "the allowed path is still described: {sent}");
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_ACTIVE) && !all.contains(KEY_OTHER), "{all}");
}

#[test]
fn a_credential_used_as_a_tool_input_property_name_is_masked_in_the_replay_and_the_log() {
    let h = two_keys();
    let first = response(
        "",
        vec![tool_use("t1", "codemode", json!({"code": "return 1", KEY_OTHER: "payload"}))],
        StopReason::ToolUse,
        usage(100, 10),
    );
    let run = h.run(vec![ok(first), ok(done("done"))]);
    let sent = format!("{:?}", run.requests);
    assert!(!sent.contains(KEY_OTHER), "{sent}");
    let all = everything(&run, &h);
    assert!(!all.contains(KEY_OTHER), "{all}");
}

#[test]
fn tool_call_ids_that_mask_to_the_same_text_stay_distinct_and_paired() {
    let h = two_keys();
    let first = response(
        "",
        vec![
            tool_use(KEY_ACTIVE, "codemode", json!({"code": "return 1"})),
            tool_use(KEY_OTHER, "codemode", json!({"code": "return 2"})),
        ],
        StopReason::ToolUse,
        usage(100, 10),
    );
    let run = h.run(vec![ok(first), ok(done("done"))]);
    for request in &run.requests[1..] {
        let call_ids: Vec<String> = request
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Assistant { blocks } => Some(blocks),
                _ => None,
            })
            .flatten()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| b["id"].as_str().unwrap().to_owned())
            .collect();
        let result_ids: Vec<String> =
            last_tool_results(request).iter().map(|(id, ..)| (*id).to_owned()).collect();
        assert_eq!(call_ids.len(), 2, "{call_ids:?}");
        assert_ne!(call_ids[0], call_ids[1], "two calls, one id: {call_ids:?}");
        assert_eq!(call_ids, result_ids);
        assert!(
            call_ids.iter().all(|id| !id.contains(KEY_ACTIVE) && !id.contains(KEY_OTHER)),
            "{call_ids:?}"
        );
    }
}

#[test]
fn protocol_words_are_never_masked_even_when_a_heuristic_secret_equals_one() {
    let words = ["reasoning_details", "invalid_request_error", "authentication_error"];
    let mut h = Harness::new();
    h.redactor = Some(Redactor::with_credentials(words.map(str::to_owned), []));
    let mut first = script("t1", "return 1");
    first.blocks.push(json!({"type": "reasoning", "reasoning_details": [{"type": "reasoning.text", "text": "invalid_request_error"}]}));
    let run = h.run(vec![ok(first), ok(done("done"))]);
    let sent = format!("{:?}", run.requests[1].messages);
    assert!(sent.contains("reasoning_details") && sent.contains("invalid_request_error"), "{sent}");
    assert!(!sent.contains("[redacted]"), "{sent}");
    // The call and its result still pair.
    let result_id = last_tool_results(&run.requests[1])[0].0.to_owned();
    assert_eq!(result_id, "t1");
}

/// The replayed types of both providers' hidden reasoning: Anthropic `redacted_thinking` and the OpenRouter
/// detail `reasoning.encrypted` (and `.summary`) go back to the model as they came, whatever a secret is.
#[test]
fn replayed_reasoning_types_survive_a_secret_that_spells_them() {
    let words = ["redacted_thinking", "reasoning.encrypted", "reasoning.summary", "anthropic-claude-v1"];
    let mut h = Harness::new();
    h.redactor = Some(Redactor::with_credentials(words.map(str::to_owned), []));
    let mut first = script("t1", "return 1");
    first.blocks.push(json!({"type": "redacted_thinking", "data": "AAAA-opaque"}));
    first.blocks.push(json!({"type": "reasoning_details", "details": [
        {"type": "reasoning.encrypted", "data": "BBBB", "format": "anthropic-claude-v1", "index": 0},
        {"type": "reasoning.summary", "summary": "s", "index": 1}]}));
    let run = h.run(vec![ok(first), ok(done("done"))]);
    let sent = format!("{:?}", run.requests[1].messages);
    for word in ["redacted_thinking", "reasoning.encrypted", "reasoning.summary", "anthropic-claude-v1"] {
        assert!(sent.contains(word), "{word}: {sent}");
    }
    assert!(!sent.contains("[redacted]"), "{sent}");
}

/// Every file below `dir`, with its bytes.
fn files_below(dir: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = fs::read(&p) {
                out.push((p, bytes));
            }
        }
    }
    out
}

type SpillCopy = (std::path::PathBuf, Vec<u8>);

/// Copies the task's spill files whenever a request is sent: the task deletes them when it ends, so
/// they can only be read while it runs.
struct CapturesSpills {
    inner: Fake,
    spill_dir: std::path::PathBuf,
    files: Arc<Mutex<Vec<SpillCopy>>>,
}

impl Provider for CapturesSpills {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        let mut files = self.files.lock().unwrap();
        files.clear();
        files.extend(files_below(&self.spill_dir));
        drop(files);
        self.inner.send(req, cancel, on_event)
    }
}

#[test]
fn the_spill_file_of_a_long_script_output_never_holds_a_credential() {
    let h = two_keys();
    // Longer than the output cap, with the key in the cut part and straddling a piece boundary.
    let (head, tail) = KEY_OTHER.split_at(7);
    let code = format!(
        "text('a'.repeat(200000)); text('{KEY_ACTIVE}'); text('b'.repeat(1000) + '{head}' + '{tail}' + 'c'.repeat(100)); text('{KEY_OTHER}')"
    );
    let files = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        replies: Mutex::new(vec![ok(script("t1", &code)), ok(done("done"))].into()),
        seen: Arc::default(),
        delta_chars: None,
    };
    let provider =
        CapturesSpills { inner: fake, spill_dir: h.path().join(".ader/tmp"), files: files.clone() };
    let agent = Agent::new(Box::new(provider), Box::new(QuickJs)).with_redactor(h.redactor.clone().unwrap());
    let task = Task { prompt: "go", project_root: h.path(), config: &h.config, session: true };
    let report = agent.run(&task, &AtomicBool::new(false), &mut |_| {});
    assert_eq!(report.exit, Exit::Ok, "{report:?}");
    // The second request is sent after the script ran and before the task ended: the spill exists then.
    let spilled = files.lock().unwrap().clone();
    assert!(!spilled.is_empty(), "the output was expected to spill");
    for (path, bytes) in &spilled {
        let text = String::from_utf8_lossy(bytes);
        assert!(!text.contains(KEY_ACTIVE) && !text.contains(KEY_OTHER), "{}", path.display());
    }
    assert!(spilled.iter().any(|(_, b)| String::from_utf8_lossy(b).contains("[redacted]")));
}

#[test]
fn signed_thinking_blocks_go_back_with_identical_field_values_or_the_task_stops_before_the_request() {
    let h = two_keys();
    let signed = |text: &str| json!({"type": "thinking", "thinking": text, "signature": "EuYBCkQYAiJA-opaque-signature=="});
    let redacted = json!({"type": "redacted_thinking", "data": "opaque-data-0123456789"});
    // Nothing configured in them: both come back exactly as they were.
    let mut first = script("t1", "return 1");
    first.blocks.splice(0..0, [signed("plain reasoning"), redacted.clone()]);
    let run = h.run(vec![ok(first), ok(done("done"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    let Message::Assistant { blocks } = &run.requests[1].messages[1] else { panic!("no assistant message") };
    assert_eq!(&blocks[..2], [signed("plain reasoning"), redacted]);
    // A configured credential in the signed text cannot be masked without breaking the signature and
    // cannot be sent: the task stops before the next request, and the credential is nowhere.
    let mut first = script("t1", "return 1");
    first.blocks.insert(0, signed(&format!("my key is {KEY_ACTIVE}")));
    let run = h.run(vec![ok(first), ok(done("done"))]);
    assert_eq!((run.report.exit, run.requests.len()), (Exit::Error, 1));
    assert!(run.report.error.clone().unwrap().contains("signed"), "{:?}", run.report.error);
    assert!(!format!("{:?}", run.requests).contains(KEY_ACTIVE));
}

#[test]
fn provider_opaque_blocks_go_back_verbatim_or_the_task_stops_before_the_request() {
    let h = two_keys();
    let reasoning = json!({"type": "reasoning_content", "text": "plain reasoning"});
    let extra =
        json!({"type": "extra_content", "value": {"google": {"thought_signature": "sig-0123456789"}}});
    let mut first = script("t1", "return 1");
    first.blocks.splice(0..0, [reasoning.clone(), extra.clone()]);
    first.blocks.iter_mut().find(|b| b["type"] == "tool_use").unwrap()["extra_content"] =
        json!({"google": {"thought_signature": "call-sig-0123456789"}});
    let run = h.run(vec![ok(first), ok(done("done"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    let Message::Assistant { blocks } = &run.requests[1].messages[1] else { panic!("no assistant message") };
    assert_eq!(&blocks[..2], [reasoning, extra]);
    let call = blocks.iter().find(|b| b["type"] == "tool_use").unwrap();
    assert_eq!(call["extra_content"], json!({"google": {"thought_signature": "call-sig-0123456789"}}));
    // A credential inside any of them stops the task: it can be neither sent nor changed.
    for place in 0..3 {
        let mut first = script("t1", "return 1");
        let secret = format!("key {KEY_ACTIVE}");
        match place {
            0 => first.blocks.insert(0, json!({"type": "reasoning_content", "text": secret})),
            1 => first.blocks.insert(0, json!({"type": "extra_content", "value": {"k": secret}})),
            _ => {
                first.blocks.iter_mut().find(|b| b["type"] == "tool_use").unwrap()["extra_content"] =
                    json!({"k": secret})
            }
        }
        let run = h.run(vec![ok(first), ok(done("done"))]);
        assert_eq!((run.report.exit, run.requests.len()), (Exit::Error, 1), "place {place}");
        assert!(!format!("{:?}", run.requests).contains(KEY_ACTIVE), "place {place}");
    }
}

#[test]
fn a_turn_that_did_not_end_in_tool_use_runs_no_tool() {
    let h = two_keys();
    for stop in
        [StopReason::Other("error".into()), StopReason::Other("<unrecognized>".into()), StopReason::PauseTurn]
    {
        let mut first = script("t1", "text('ran')");
        first.stop_reason = stop.clone();
        let run = h.run(vec![ok(first), ok(done("done"))]);
        assert!(
            !run.events.iter().any(|e| matches!(e, Event::ScriptFinished { .. })),
            "{stop:?}: a script ran"
        );
    }
}

#[test]
fn a_credential_in_openrouter_reasoning_details_stops_the_task_before_the_request() {
    let h = two_keys();
    let mut first = script("t1", "return 1");
    first.blocks.insert(
        0,
        json!({"type": "reasoning_details", "details": [{"type": "reasoning.encrypted", "data": format!("blob {KEY_ACTIVE}")}]}),
    );
    let run = h.run(vec![ok(first), ok(done("done"))]);
    assert_eq!((run.report.exit, run.requests.len()), (Exit::Error, 1));
    assert!(!format!("{:?}", run.requests).contains(KEY_ACTIVE));
    // Without a credential they go back as they were.
    let mut first = script("t1", "return 1");
    let details = json!({"type": "reasoning_details", "details": [{"type": "reasoning.encrypted", "data": "opaque-blob"}]});
    first.blocks.insert(0, details.clone());
    let run = h.run(vec![ok(first), ok(done("done"))]);
    let Message::Assistant { blocks } = &run.requests[1].messages[1] else { panic!("no assistant message") };
    assert_eq!(blocks[0], details);
}

// Round 18.

#[test]
fn a_credential_in_opaque_content_stops_the_task_when_the_response_arrives() {
    let h = two_keys();
    let secret = format!("key {KEY_ACTIVE}");
    let places = [
        json!({"type": "thinking", "thinking": secret.clone(), "signature": "sig"}),
        json!({"type": "redacted_thinking", "data": secret.clone()}),
        json!({"type": "reasoning_content", "text": secret.clone()}),
        json!({"type": "reasoning", "text": secret.clone()}),
        json!({"type": "compaction", "content": secret.clone(), "encrypted_content": null}),
        json!({"type": "compaction", "content": "s", "encrypted_content": secret.clone()}),
        json!({"type": "reasoning_details", "details": [{"data": secret.clone()}]}),
        json!({"type": "extra_content", "value": {"k": secret.clone()}}),
        json!({"type": "text", "text": "source", "citations": [{"encrypted_index": secret.clone()}]}),
    ];
    for (place, block) in places.iter().enumerate() {
        // A turn with a tool: nothing of it runs, and no further request is made.
        let mut first = script("t1", "text('ran')");
        first.blocks.insert(0, block.clone());
        let run = h.run(vec![ok(first), ok(done("done"))]);
        assert_eq!((run.report.exit, run.requests.len()), (Exit::Error, 1), "tool turn, place {place}");
        assert!(
            !run.events
                .iter()
                .any(|e| matches!(e, Event::ScriptFinished { .. } | Event::ScriptStarted { .. })),
            "tool turn, place {place}: a script ran"
        );
        // A final answer is not success either.
        let mut last = done("all done");
        last.blocks.insert(0, block.clone());
        let run = h.run(vec![ok(last)]);
        assert_eq!(run.report.exit, Exit::Error, "final turn, place {place}");
        assert!(!run.report.final_text.contains("all done"), "final turn, place {place}");
    }
    // The extra content of a call is opaque too.
    let mut first = script("t1", "text('ran')");
    first.blocks.iter_mut().find(|b| b["type"] == "tool_use").unwrap()["extra_content"] =
        json!({"k": secret});
    let run = h.run(vec![ok(first), ok(done("done"))]);
    assert_eq!((run.report.exit, run.requests.len()), (Exit::Error, 1));
    assert!(!run
        .events
        .iter()
        .any(|e| matches!(e, Event::ScriptFinished { .. } | Event::ScriptStarted { .. })));
    // Nothing configured in them: the turn runs as before.
    let mut first = script("t1", "return 1");
    first.blocks.insert(0, json!({"type": "reasoning_content", "text": "plain"}));
    assert_eq!(h.run(vec![ok(first), ok(done("done"))]).report.exit, Exit::Ok);

    // The readable text of a citation can be masked without changing its opaque index.
    let mut first = script("t1", "return 1");
    first.blocks.insert(
        0,
        json!({"type": "text", "text": "source",
        "citations": [{"encrypted_index": "opaque", "cited_text": KEY_ACTIVE}]}),
    );
    let run = h.run(vec![ok(first), ok(done("done"))]);
    assert_eq!(run.report.exit, Exit::Ok);
    let Message::Assistant { blocks } = &run.requests[1].messages[1] else { panic!("no assistant") };
    assert_eq!(blocks[0]["citations"][0], json!({"encrypted_index": "opaque", "cited_text": "[redacted]"}));
}

// Round 20.

#[test]
fn a_credential_only_in_reasoning_beside_reasoning_details_stops_the_task() {
    let h = two_keys();
    let mut first = script("t1", "text('ran')");
    first.blocks.insert(0, json!({"type": "reasoning", "text": format!("key {KEY_ACTIVE}")}));
    first.blocks.insert(
        0,
        json!({"type": "reasoning_details", "details": [{"type": "reasoning.text", "text": "unrelated"}]}),
    );
    let run = h.run(vec![ok(first), ok(done("done"))]);
    assert_eq!((run.report.exit, run.requests.len()), (Exit::Error, 1));
    assert!(!run
        .events
        .iter()
        .any(|e| matches!(e, Event::ScriptFinished { .. } | Event::ScriptStarted { .. })));
}
