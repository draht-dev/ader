//! Task budgets in the agent loop: the note from 80 % on, the unchanged prompt prefix, and
//! `task_min`, which ends a running script and a running model request alike.

use std::collections::VecDeque;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ader_config::{Config, SandboxBackend};
use ader_core::{Agent, Event, Exit, Prefix, Report, Task};
use ader_engine::QuickJs;
use ader_llm::{
    LlmError, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage, UsageKnown,
};
use serde_json::{json, Value};
use tempfile::TempDir;

/// Longest a stop may take on a loaded machine. Every script and request below would run for
/// minutes if nothing ended it.
const PROMPT: Duration = Duration::from_secs(30);

/// The time a task gets in these tests: enough for a loaded machine to get to the first request.
const TIME_MS: u64 = 3000;

enum Step {
    Reply(Response),
    /// Answers after this time, whatever the flag says.
    Late(Duration, Response),
    /// Streams this text, then waits for the flag.
    Hang(&'static str),
}

struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Provider for Scripted {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        self.seen.lock().unwrap().push(req.clone());
        let step = self.steps.lock().unwrap().pop_front().expect("no more requests were expected");
        match step {
            Step::Reply(response) => Ok(response),
            Step::Late(after, response) => {
                std::thread::sleep(after);
                Ok(response)
            }
            Step::Hang(text) => {
                on_event(StreamEvent::TextDelta(text));
                let since = Instant::now();
                while !cancel.load(Ordering::SeqCst) {
                    assert!(since.elapsed() < Duration::from_secs(120), "the request was never stopped");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(LlmError::Cancelled)
            }
        }
    }
}

fn response(text: &str, scripts: &[&str], stop_reason: StopReason) -> Response {
    let tool_uses: Vec<ToolUse> = scripts
        .iter()
        .enumerate()
        .map(|(i, code)| ToolUse {
            id: format!("t{i}"),
            name: "codemode".into(),
            input: json!({ "code": code }),
            invalid: None,
        })
        .collect();
    let mut blocks = vec![json!({"type": "text", "text": text})];
    blocks.extend(
        tool_uses.iter().map(|t| json!({"type": "tool_use", "id": t.id, "name": t.name, "input": t.input})),
    );
    Response {
        id: "msg".into(),
        model: "m".into(),
        blocks,
        text: text.into(),
        tool_uses,
        stop_reason,
        usage: Usage { input: 90, output: 10, cache_read: 0, cache_write: 0 },
        known: UsageKnown::ALL,
        reported_cost_usd: None,
        total_tokens: None,
        cache_write_5m: 0,
        earlier_attempts: Vec::new(),
    }
}

fn scripts(code: &[&str]) -> Step {
    Step::Reply(response("Working on it.", code, StopReason::ToolUse))
}

fn done(text: &str) -> Response {
    response(text, &[], StopReason::EndTurn)
}

struct Run {
    dir: TempDir,
    report: Report,
    events: Vec<Event>,
    requests: Vec<Request>,
    took: Duration,
}

impl Run {
    fn session(&self) -> Vec<Value> {
        let text = fs::read_to_string(self.report.session_path.as_ref().unwrap()).unwrap();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    /// The tool results the last request carried, oldest first.
    fn results(&self) -> Vec<String> {
        let last = self.requests.last().unwrap();
        last.messages
            .iter()
            .filter_map(|m| match m {
                Message::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    fn assert_out_of_time(&self) {
        assert_eq!(
            (self.report.exit, self.report.exit.code()),
            (Exit::BudgetExceeded, 3),
            "{:?}",
            self.report
        );
        assert!(self.took < PROMPT, "it took {:?}", self.took);
        let exceeded: Vec<_> =
            self.events.iter().filter(|e| matches!(e, Event::BudgetExceeded { .. })).collect();
        assert!(
            matches!(exceeded[..], [Event::BudgetExceeded { rule: "budget.task_min", .. }]),
            "{exceeded:?}"
        );
        assert!(self.report.final_text.contains("time budget"), "{}", self.report.final_text);
        let session = self.session();
        let summary = session.last().unwrap();
        assert_eq!(
            (&summary["type"], &summary["exit"], &summary["exit_code"], &summary["budget_rule"]),
            (&json!("summary"), &json!("budget_exceeded"), &json!(3), &json!("budget.task_min")),
            "{summary}"
        );
        assert_eq!(summary["budget_exceeded"], true);
    }
}

fn run_with(steps: Vec<Step>, cancel: &AtomicBool, tweak: impl FnOnce(&mut Config)) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Off;
    tweak(&mut config);
    let seen = Arc::default();
    let provider = Scripted { steps: Mutex::new(steps.into()), seen: Arc::clone(&seen) };
    let agent = Agent::new(Box::new(provider), Box::new(QuickJs));
    let mut events = Vec::new();
    let started = Instant::now();
    let task = Task { prompt: "do it", project_root: dir.path(), config: &config, session: true };
    let report = agent.run(&task, cancel, &mut |e| events.push(e));
    let took = started.elapsed();
    let requests = seen.lock().unwrap().clone();
    Run { dir, report, events, requests, took }
}

fn run(steps: Vec<Step>, tweak: impl FnOnce(&mut Config)) -> Run {
    run_with(steps, &AtomicBool::new(false), tweak)
}

fn time(ms: u64) -> impl FnOnce(&mut Config) {
    move |c| c.budget.task_time = Some(Duration::from_millis(ms))
}

fn notes(text: &str) -> Vec<&str> {
    text.lines().filter(|l| l.starts_with("Budget note: ")).collect()
}

const WRITE: &str = "await tools.fs.write({ path: 'a', content: 'x'.repeat(420000) })";

#[test]
fn a_budget_is_noted_once_in_the_tool_result_that_follows_the_crossing() {
    // 1 MB: 40 %, 80.1 %, then nothing more of it. Tokens: 100 a turn of 480, so 62 % at the third
    // turn and 83 % at the fourth.
    let r = run(
        vec![
            scripts(&[WRITE]),
            scripts(&[WRITE]),
            scripts(&["return 'third'"]),
            scripts(&["return 'fourth'"]),
            Step::Reply(done("ok")),
        ],
        |c| {
            c.budget.write_mb = 1;
            c.budget.tokens = 480;
        },
    );
    // The final answer passes the token budget, which is no failure.
    assert_eq!(r.report.exit, Exit::Ok, "{:?}", r.report);
    let results = r.results();
    let noted: Vec<Vec<&str>> = results.iter().map(|t| notes(t)).collect();
    assert_eq!(noted.iter().map(Vec::len).collect::<Vec<_>>(), [0, 1, 0, 1], "{noted:?}");
    assert!(noted[1][0].contains("budget.write_mb is at 80 %"), "{noted:?}");
    assert!(noted[3][0].contains("budget.tokens is at 83 %"), "{noted:?}");
    // It is the end of the result, and the log has what the model got.
    assert!(results[1].ends_with(noted[1][0]) && results[3].contains("fourth\nBudget note: "));
    let logged: Vec<Value> = r.session().into_iter().filter(|l| l["type"] == "tool_result").collect();
    assert_eq!(logged.iter().map(|l| l["content"].as_str().unwrap()).collect::<Vec<_>>(), results);
}

/// What is used of a budget must not touch the cached part of a request: not the tool, not the
/// system prompt, not a message that was already sent.
#[test]
fn budget_use_changes_neither_the_prefix_nor_the_history() {
    let limits = |c: &mut Config| {
        c.budget.write_mb = 1;
        c.budget.tokens = 600;
    };
    let mut config = Config::default();
    limits(&mut config);
    let prefix = Prefix::new(&config);
    // Uses nothing of `write_mb`; then crosses its 80 % at the second turn and is refused at the third.
    for (code, noted) in [("return 1", false), (WRITE, true)] {
        let mut steps: Vec<Step> = (0..4).map(|_| scripts(&[code])).collect();
        steps.push(Step::Reply(done("ok")));
        let r = run(steps, limits);
        assert_eq!(r.requests.len(), 5);
        assert_eq!(r.results().iter().any(|t| !notes(t).is_empty()), noted);
        for request in &r.requests {
            assert_eq!((&request.tool, &request.system), (&prefix.tool, &prefix.system));
        }
        let session = r.session();
        let hashes: Vec<_> = session.iter().filter(|l| l["type"] == "assistant").collect();
        assert_eq!(hashes.len(), 5);
        assert!(hashes.iter().all(|l| l["prefix_hash"] == prefix.hash.as_str()));
        for pair in r.requests.windows(2) {
            let (before, after) = (without_cache_flags(&pair[0]), without_cache_flags(&pair[1]));
            assert_eq!(after[..before.len()], before[..]);
        }
    }
}

fn without_cache_flags(request: &Request) -> Vec<Message> {
    let mut messages = request.messages.clone();
    for m in &mut messages {
        if let Message::User { cache, .. } | Message::ToolResult { cache, .. } = m {
            *cache = false;
        }
    }
    messages
}

/// Budgets are per task: one `-p` run, or one prompt of an rpc session.
#[test]
fn a_new_task_starts_with_full_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.budget.write_mb = 1;
    // The first write takes the whole budget, so the second is refused, in each task.
    let write = "await tools.fs.write({ path: 'a', content: 'x'.repeat(1 << 20) }); \
                 try { await tools.fs.write({ path: 'b', content: 'x' }) } catch (e) { return e.rule }";
    let steps = [scripts(&[write]), Step::Reply(done("ok")), scripts(&[write]), Step::Reply(done("ok"))];
    let provider = Scripted { steps: Mutex::new(steps.into()), seen: Arc::default() };
    let seen = Arc::clone(&provider.seen);
    let agent = Agent::new(Box::new(provider), Box::new(QuickJs));
    for _ in 0..2 {
        let task = Task { prompt: "do it", project_root: dir.path(), config: &config, session: false };
        let report = agent.run(&task, &AtomicBool::new(false), &mut |_| {});
        assert_eq!((report.exit, report.scripts_failed), (Exit::Ok, 0));
        let requests = seen.lock().unwrap();
        let Some(Message::ToolResult { content, .. }) = requests.last().unwrap().messages.last() else {
            panic!("no tool result: {requests:?}")
        };
        assert!(content.contains("budget.write_mb"), "{content}");
    }
}

#[test]
fn the_time_budget_ends_a_running_script_and_the_ones_after_it() {
    let r = run(
        vec![scripts(&["while (true) {}", "await tools.fs.write({ path: 'late', content: 'x' })"])],
        time(TIME_MS),
    );
    r.assert_out_of_time();
    assert!(!r.dir.path().join("late").exists());
    assert_eq!((r.requests.len(), r.report.scripts), (1, 1));
    assert!(
        r.report.final_text.contains("1 script the model asked for last was not run"),
        "{}",
        r.report.final_text
    );
    assert!(r.report.final_text.contains("after 1 turn,"), "{}", r.report.final_text);
    assert!(r.report.final_text.contains("Working on it."), "{}", r.report.final_text);
    // The script that was stopped is in the log, with the rule that stopped it.
    let session = r.session();
    let results: Vec<_> = session.iter().filter(|l| l["type"] == "tool_result").collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["is_error"], true);
    // Like every other budget: a violation with all its fields.
    let content = results[0]["content"].as_str().unwrap();
    for part in [
        "Violation",
        "\"kind\":\"budget\"",
        "\"rule\":\"budget.task_min\"",
        "\"limit\":",
        "\"used\":",
        "\"hint\":",
    ] {
        assert!(content.contains(part), "{part}: {content}");
    }
}

#[test]
fn the_time_budget_ends_a_program_a_script_waits_for() {
    let r = run(
        vec![scripts(&["return await tools.exec({ cmd: 'sleep', args: ['300'], timeout_s: 600 })"])],
        |c| {
            c.allow.exec = vec!["sleep".into()];
            c.budget.script_s = 600;
            time(TIME_MS)(c);
        },
    );
    r.assert_out_of_time();
}

#[test]
fn the_time_budget_ends_a_running_model_request() {
    let r = run(vec![scripts(&["return 1"]), Step::Hang("I will now")], time(TIME_MS));
    r.assert_out_of_time();
    assert!(r.report.final_text.ends_with("I will now"), "{}", r.report.final_text);
    assert!(r.report.final_text.contains("1 script ran"), "{}", r.report.final_text);
    // The provider may bill what it streamed: the call is booked, at an unknown cost.
    let session = r.session();
    assert_eq!(session.iter().filter(|l| l["type"] == "assistant").count(), 1);
}

#[test]
fn no_request_is_sent_and_no_script_runs_once_the_time_is_over() {
    let late = |r| Step::Late(Duration::from_millis(TIME_MS + 200), r);
    let write = "await tools.fs.write({ path: 'late', content: 'x' })";
    let r = run(vec![late(response("", &[write], StopReason::ToolUse))], time(TIME_MS));
    r.assert_out_of_time();
    assert_eq!((r.requests.len(), r.report.scripts), (1, 0));
    assert!(!r.dir.path().join("late").exists());
    // An answer that is there is not thrown away.
    let r = run(vec![late(done("the answer"))], time(TIME_MS));
    assert_eq!((r.report.exit, r.report.final_text.as_str()), (Exit::Ok, "the answer"));
}

#[test]
fn a_cancel_stays_a_cancel_under_a_time_budget() {
    let cancel = AtomicBool::new(false);
    let r = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            cancel.store(true, Ordering::SeqCst);
        });
        run_with(vec![Step::Hang("x")], &cancel, time(600_000))
    });
    assert_eq!(r.report.exit, Exit::Cancelled);
    assert!(r.took < PROMPT, "{:?}", r.took);
    assert!(!r.events.iter().any(|e| matches!(e, Event::BudgetExceeded { .. })));
}

#[test]
fn the_limit_of_a_script_is_still_its_own() {
    let r = run(vec![scripts(&["while (true) {}"]), Step::Reply(done("ok"))], |c| {
        c.budget.script_s = 1;
        time(600_000)(c);
    });
    assert_eq!(r.report.exit, Exit::Ok);
    assert!(r.results()[0].contains("\"rule\":\"budget.script_s\""), "{}", r.results()[0]);
}
