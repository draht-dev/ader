//! Several prompts in one conversation: what the provider is sent for the second one, after every
//! way the first can end.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ader_config::{Config, Sandbox, SandboxBackend};
use ader_core::{Agent, Conversation, Exit, ProjectContext, Report, Task};
use ader_engine::QuickJs;
use ader_hooks::Redactor;
use ader_llm::{
    LlmError, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage, UsageKnown,
};
use serde_json::{json, Value};
use tempfile::TempDir;

type Reply = Result<Response, LlmError>;

struct Fake {
    replies: Mutex<VecDeque<Reply>>,
    seen: Arc<Mutex<Vec<Request>>>,
    /// Set while the request with this number (from 1) is answered: a Ctrl+C during the call.
    cancel_at: Option<(usize, Arc<AtomicBool>)>,
}

impl Provider for Fake {
    fn send(&self, req: &Request, _cancel: &AtomicBool, _on_event: &mut dyn FnMut(StreamEvent<'_>)) -> Reply {
        let mut seen = self.seen.lock().unwrap();
        seen.push(req.clone());
        if let Some((n, flag)) = &self.cancel_at {
            if *n == seen.len() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        self.replies.lock().unwrap().pop_front().expect("a reply for every request")
    }
}

fn response(blocks: Vec<Value>, stop: StopReason) -> Response {
    let field = |b: &Value, k: &str| b[k].as_str().unwrap_or_default().to_owned();
    let of = |kind: &str| blocks.iter().filter(|b| b["type"] == kind).cloned().collect::<Vec<_>>();
    Response {
        id: "msg".into(),
        model: "claude-haiku-5-5".into(),
        text: of("text").iter().map(|b| field(b, "text")).collect(),
        tool_uses: of("tool_use")
            .iter()
            .map(|b| ToolUse {
                id: field(b, "id"),
                name: field(b, "name"),
                input: b["input"].clone(),
                invalid: None,
            })
            .collect(),
        blocks,
        stop_reason: stop,
        usage: Usage { input: 100, output: 10, cache_read: 0, cache_write: 0 },
        known: UsageKnown::ALL,
        reported_cost_usd: None,
        total_tokens: None,
        cache_write_5m: 0,
        earlier_attempts: Vec::new(),
    }
}

fn text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn thinking() -> Value {
    json!({"type": "thinking", "thinking": "hm", "signature": "sig"})
}

fn call(id: &str, code: &str) -> Value {
    json!({"type": "tool_use", "id": id, "name": "codemode", "input": {"code": code}})
}

fn done(answer: &str) -> Reply {
    Ok(response(vec![text(answer)], StopReason::EndTurn))
}

fn scripts(calls: &[(&str, &str)]) -> Reply {
    Ok(response(calls.iter().map(|(id, code)| call(id, code)).collect(), StopReason::ToolUse))
}

struct Session {
    dir: TempDir,
    config: Config,
    redactor: Redactor,
    project: ProjectContext,
    cancel_at: Option<usize>,
}

impl Session {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            config: Config {
                sandbox: Sandbox { backend: SandboxBackend::Off, ..Config::default().sandbox },
                ..Config::default()
            },
            redactor: Redactor::default(),
            project: ProjectContext::default(),
            cancel_at: None,
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Runs `prompts` in one conversation; returns their reports and all requests.
    fn run(&self, prompts: &[&str], replies: Vec<Reply>) -> (Vec<Report>, Vec<Request>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let provider = Fake {
            replies: Mutex::new(replies.into()),
            seen: seen.clone(),
            cancel_at: self.cancel_at.map(|n| (n, cancel.clone())),
        };
        let agent = Agent::new(Box::new(provider), Box::new(QuickJs))
            .with_redactor(self.redactor.clone())
            .with_project(self.project.clone());
        let mut conversation = Conversation::new();
        let reports = prompts
            .iter()
            .map(|prompt| {
                let task = Task { prompt, project_root: self.path(), config: &self.config, session: true };
                let report = agent.run_in(&mut conversation, &task, &cancel, &mut |_| {});
                cancel.store(false, Ordering::Relaxed);
                report
            })
            .collect();
        let requests = seen.lock().unwrap().clone();
        assert_valid(&requests);
        (reports, requests)
    }
}

/// The rules of the providers for a history: every call is answered right behind its message and only
/// there, and no assistant message is empty, blank or ends in thinking.
fn assert_valid(requests: &[Request]) {
    for request in requests {
        let mut open: Vec<String> = Vec::new();
        for (i, message) in request.messages.iter().enumerate() {
            match message {
                Message::ToolResult { tool_use_id, .. } => {
                    let at = open.iter().position(|id| id == tool_use_id);
                    open.remove(at.unwrap_or_else(|| panic!("message {i}: a result without a call")));
                }
                Message::User { text, .. } => {
                    assert!(open.is_empty(), "message {i}: calls without a result: {open:?}");
                    assert!(!text.trim().is_empty(), "message {i} is blank");
                }
                Message::Assistant { blocks } => {
                    assert!(open.is_empty(), "message {i}: calls without a result: {open:?}");
                    assert!(!blocks.is_empty(), "message {i} is empty");
                    assert_ne!(blocks.last().unwrap()["type"], "thinking", "message {i} ends in thinking");
                    for block in blocks {
                        assert!(
                            block["text"].as_str().is_none_or(|t| !t.trim().is_empty()),
                            "message {i}: blank text"
                        );
                        if block["type"] == "tool_use" {
                            open.push(block["id"].as_str().unwrap().to_owned());
                        }
                    }
                }
            }
        }
        assert!(open.is_empty(), "calls without a result: {open:?}");
    }
}

fn plain(messages: &[Message]) -> Vec<Message> {
    let mut messages = messages.to_vec();
    for message in &mut messages {
        if let Message::User { cache, .. } | Message::ToolResult { cache, .. } = message {
            *cache = false;
        }
    }
    messages
}

/// Every request begins with all messages of the one before it.
fn assert_append_only(requests: &[Request]) {
    for (earlier, later) in requests.iter().zip(&requests[1..]) {
        let (before, after) = (plain(&earlier.messages), plain(&later.messages));
        assert!(after.len() > before.len());
        assert_eq!(after[..before.len()], before[..]);
    }
}

fn user(text: &str) -> Message {
    Message::User { text: text.into(), cache: false }
}

fn log(report: &Report) -> Vec<Value> {
    let text = fs::read_to_string(report.session_path.as_ref().unwrap()).unwrap();
    text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn prefix_hash(report: &Report) -> String {
    log(report)[0]["prefix_hash"].as_str().unwrap().to_owned()
}

#[test]
fn prompts_share_the_prefix_bytes_and_an_append_only_history() {
    let mut s = Session::new();
    fs::write(s.path().join("AGENTS.md"), "Use tabs.\n").unwrap();
    s.project = ProjectContext::load(s.path(), &s.config).unwrap().0;
    let (reports, requests) = s.run(
        &["first", "second", "third"],
        vec![
            scripts(&[("a", "await tools.fs.write({ path: 'AGENTS.md', content: 'Use spaces.' })")]),
            Ok(response(vec![thinking(), text("one")], StopReason::EndTurn)),
            scripts(&[("b", "store('n', 41)")]),
            done("two"),
            scripts(&[("c", "return load('n') + 1")]),
            done("three"),
        ],
    );
    assert!(reports.iter().all(|r| r.exit == Exit::Ok), "{reports:?}");
    assert_append_only(&requests);
    for request in &requests {
        assert_eq!((&request.system, &request.tool), (&requests[0].system, &requests[0].tool));
    }
    // The script changed the file; the session keeps what it read at its start.
    assert!(requests[5].system[1].text.contains("Use tabs."));
    assert_eq!(prefix_hash(&reports[0]), prefix_hash(&reports[2]));

    let second = plain(&requests[2].messages);
    assert_eq!(second[3], Message::Assistant { blocks: vec![thinking(), text("one")] });
    assert_eq!(second[4], user("second"));
    let Some(Message::ToolResult { content, .. }) = requests[5].messages.last() else { panic!() };
    assert!(content.ends_with("\n42"), "the store ends with the prompt: {content}");
}

#[test]
fn a_new_prompt_keeps_a_cache_breakpoint_where_the_last_request_ended() {
    let s = Session::new();
    let (_, requests) = s.run(&["first", "second"], vec![done("one"), done("two")]);
    let flags: Vec<bool> =
        requests[1].messages.iter().map(|m| matches!(m, Message::User { cache: true, .. })).collect();
    assert_eq!(flags, [true, false, true]);
}

fn cached(mut reply: Reply, read: u64, write: u64) -> Reply {
    if let Ok(response) = &mut reply {
        response.usage = Usage { input: 0, output: 1, cache_read: read, cache_write: write };
    }
    reply
}

/// The `cache_miss` of every line of the cost log.
fn logged_misses(s: &Session) -> Vec<Value> {
    let log = fs::read_to_string(s.path().join(".ader/costs.jsonl")).unwrap();
    log.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()["cache_miss"].clone()).collect()
}

#[test]
fn a_cache_that_lost_what_was_sent_is_noticed_across_prompts() {
    let s = Session::new();
    s.run(
        &["first", "second", "third"],
        vec![
            cached(scripts(&[("a", "return 1")]), 0, 1000),
            cached(done("one"), 1000, 50),
            cached(done("two"), 1050, 50),
            cached(done("three"), 400, 750),
        ],
    );
    let lost = json!({"reason": "unexplained", "expected": 1100, "read": 400});
    assert_eq!(logged_misses(&s), [Value::Null, Value::Null, Value::Null, lost]);
}

#[test]
fn nothing_ader_does_to_a_conversation_looks_like_a_changed_history() {
    // Every way a prompt can end, each followed by a request that reads nothing: were a sent message changed, the
    // reason would say so.
    let s = Session::new();
    s.run(
        &["first", "second", "third", "fourth"],
        vec![
            cached(Ok(response(vec![thinking(), text("cut")], StopReason::MaxTokens)), 0, 1000),
            cached(scripts(&[("a", "return 1")]), 0, 1000),
            Err(LlmError::InvalidRequest("no".into())),
            cached(done("three"), 0, 1000),
            Err(LlmError::InvalidRequest("no".into())),
        ],
    );
    let reasons: Vec<Value> = logged_misses(&s).iter().map(|miss| miss["reason"].clone()).collect();
    assert_eq!(reasons, [json!(null), json!("unexplained"), json!(null), json!("unexplained"), json!(null)]);
}

#[test]
fn a_model_that_was_away_is_told_once_and_after_what_is_cached() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let replies = vec![done("one"), Err(LlmError::InvalidRequest("no".into())), done("two"), done("three")];
    let provider = Fake { replies: Mutex::new(replies.into()), seen: seen.clone(), cancel_at: None };
    let agent = Agent::new(Box::new(provider), Box::new(QuickJs));
    let s = Session::new();
    let mut conversation = Conversation::new();
    // Nobody can come back to a conversation that has not begun.
    conversation.was_away();
    for (prompt, away) in [("first", false), ("lost", true), ("second", false), ("third", false)] {
        if away {
            conversation.was_away();
        }
        let task = Task { prompt, project_root: s.path(), config: &s.config, session: false };
        agent.run_in(&mut conversation, &task, &AtomicBool::new(false), &mut |_| {});
    }
    let requests = seen.lock().unwrap().clone();
    let last = |request: &Request| match request.messages.last() {
        Some(Message::User { text, .. }) => text.clone(),
        other => panic!("{other:?}"),
    };
    let texts: Vec<String> = requests.iter().map(last).collect();
    assert_eq!((texts[0].as_str(), texts[3].as_str()), ("first", "third"));
    // The prompt that failed was taken out again, and the note with it.
    assert!(texts[1].contains("another model") && texts[1].ends_with("\n\nlost"), "{texts:?}");
    assert!(texts[2].contains("another model") && texts[2].ends_with("\n\nsecond"), "{texts:?}");
    assert_eq!(plain(&requests[2].messages)[..2], plain(&requests[3].messages)[..2]);
}

#[test]
fn budgets_and_reports_are_per_prompt() {
    let mut s = Session::new();
    s.config.budget.tokens = 150;
    let (reports, requests) = s.run(
        &["first", "second", "third"],
        vec![done("one"), scripts(&[("a", "return 1")]), scripts(&[("b", "return 1")]), done("three")],
    );
    // 110 tokens a call: every prompt has room for one, so the sum of the session may be more.
    assert_eq!(
        reports.iter().map(|r| (r.exit, r.turns)).collect::<Vec<_>>(),
        [(Exit::Ok, 1), (Exit::BudgetExceeded, 2), (Exit::Ok, 1)]
    );
    // The call the budget stopped is answered, so the next prompt can be sent.
    assert_append_only(&requests);
    let third = plain(&requests[3].messages);
    let Message::ToolResult { tool_use_id, content, is_error, .. } = &third[third.len() - 2] else {
        panic!()
    };
    assert_eq!((tool_use_id.as_str(), *is_error), ("b", true));
    assert!(content.contains("budget"), "{content}");
}

#[test]
fn a_cancel_during_a_script_answers_every_call_of_the_turn() {
    let mut s = Session::new();
    // The flag is set when the first request is answered, so no script of the turn completes.
    s.cancel_at = Some(1);
    let (reports, requests) =
        s.run(&["first", "second"], vec![scripts(&[("a", "return 1"), ("b", "return 2")]), done("two")]);
    assert_eq!((reports[0].exit, reports[1].exit), (Exit::Cancelled, Exit::Ok));
    assert_append_only(&requests);
    let ids: Vec<&str> = requests[1]
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(plain(&requests[1].messages).last(), Some(&user("second")));
}

#[test]
fn a_cancelled_prompt_stays_and_the_model_is_told() {
    let s = Session::new();
    let (reports, requests) = s.run(&["first", "second"], vec![Err(LlmError::Cancelled), done("two")]);
    assert_eq!(reports[0].exit, Exit::Cancelled);
    let messages = plain(&requests[1].messages);
    assert_eq!((messages.len(), &messages[0], &messages[2]), (3, &user("first"), &user("second")));
    assert!(matches!(&messages[1], Message::User { text, .. } if text.contains("cancelled")));
}

#[test]
fn a_prompt_that_got_no_answer_is_taken_out_again() {
    let refused = || Err(LlmError::InvalidRequest("prompt is too long".into()));
    let no_answer: Vec<Reply> = vec![
        refused(),
        Ok(response(vec![thinking()], StopReason::MaxTokens)),
        Ok(response(vec![], StopReason::Refusal)),
    ];
    for reply in no_answer {
        let s = Session::new();
        let (reports, requests) =
            s.run(&["first", "second", "third"], vec![done("one"), reply, done("three")]);
        assert_eq!((reports[1].exit, reports[2].exit), (Exit::Error, Exit::Ok));
        let messages = plain(&requests[2].messages);
        assert_eq!(
            messages,
            [user("first"), Message::Assistant { blocks: vec![text("one")] }, user("third")]
        );
    }
}

#[test]
fn an_error_after_a_script_keeps_what_happened() {
    let s = Session::new();
    let (reports, requests) = s.run(
        &["first", "second"],
        vec![scripts(&[("a", "return 1")]), Err(LlmError::Stream("cut".into())), done("two")],
    );
    assert_eq!((reports[0].exit, reports[1].exit), (Exit::Error, Exit::Ok));
    assert_append_only(&requests);
    assert_eq!(requests[2].messages.len(), 4);
}

#[test]
fn an_answer_that_was_cut_off_stays_as_its_text() {
    let s = Session::new();
    let cut = Ok(response(vec![thinking(), text("half an ans")], StopReason::MaxTokens));
    let (_, requests) = s.run(&["first", "second"], vec![cut, done("two")]);
    assert_eq!(
        plain(&requests[1].messages),
        [user("first"), Message::Assistant { blocks: vec![text("half an ans")] }, user("second")]
    );
}

#[test]
fn an_answer_a_provider_would_not_take_back_is_not_sent_back() {
    for blocks in [vec![], vec![text(" \n")], vec![thinking()], vec![thinking(), text("")]] {
        let s = Session::new();
        let (reports, requests) =
            s.run(&["first", "second"], vec![Ok(response(blocks, StopReason::EndTurn)), done("two")]);
        assert_eq!((reports[0].exit, reports[1].exit), (Exit::Ok, Exit::Ok));
        assert_eq!(plain(&requests[1].messages), [user("first"), user("second")]);
    }
}

#[test]
fn an_answer_with_a_credential_in_opaque_content_does_not_stop_the_conversation() {
    let mut s = Session::new();
    let key = "sk-secret-0123456789";
    s.redactor = Redactor::new([key.to_owned()]);
    let leak = json!({"type": "thinking", "thinking": key, "signature": "sig"});
    let (reports, requests) = s.run(
        &["first", "second", "third"],
        vec![
            done("one"),
            Ok(response(vec![leak, call("a", "return 1")], StopReason::ToolUse)),
            done("three"),
        ],
    );
    assert_eq!((reports[1].exit, reports[2].exit), (Exit::Error, Exit::Ok));
    assert!(!format!("{:?}", requests[2]).contains(key));
}

#[test]
fn a_continued_prompt_names_the_log_it_goes_on_from() {
    let s = Session::new();
    let (reports, _) = s.run(&["first", "second"], vec![done("one"), done("two")]);
    let continues = |r: &Report| log(r).into_iter().find(|l| l["type"] == "continues");
    assert_eq!(continues(&reports[0]), None);
    let first = reports[0].session_path.as_ref().unwrap().file_name().unwrap().to_str().unwrap();
    assert_eq!(continues(&reports[1]), Some(json!({"type": "continues", "messages": 2, "session": first})));
}
