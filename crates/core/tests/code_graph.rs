//! `Agent::with_code_graph` (draht-dev/ader#22): the prompt prefix without a graph is the one without the
//! feature, and with a graph a script can call `tools.code.*` through the real agent loop.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ader_config::Config;
use ader_core::{Agent, Prefix, Task};
use ader_engine::QuickJs;
use ader_hooks::Redactor;
use ader_llm::{LlmError, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage};
use ader_tools::{catalog_with_code, DEFAULT_CODE_GRAPH};
use serde_json::{json, Value};

const T9: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../tools/tests/fixtures/t9");

struct Fake {
    replies: Mutex<VecDeque<Response>>,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Provider for Fake {
    fn send(
        &self,
        req: &Request,
        _cancel: &AtomicBool,
        _on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        self.seen.lock().unwrap().push(req.clone());
        self.replies.lock().unwrap().pop_front().ok_or_else(|| LlmError::Stream("no more replies".into()))
    }
}

fn reply(text: &str, tool_uses: Vec<ToolUse>, stop: StopReason) -> Response {
    let mut blocks = vec![];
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
        usage: Usage { input: 10, output: 5, cache_read: 0, cache_write: 0 },
        known: ader_llm::UsageKnown::ALL,
        reported_cost_usd: None,
        total_tokens: None,
        cache_write_5m: 0,
        earlier_attempts: Vec::new(),
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to.join(entry.file_name()));
        } else {
            fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

/// The T9 project, with or without its graph.
fn project(with_graph: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for part in ["src", "test"] {
        copy_dir(&Path::new(T9).join(part), &dir.path().join(part));
    }
    if with_graph {
        let graph = dir.path().join(DEFAULT_CODE_GRAPH);
        fs::create_dir_all(graph.parent().unwrap()).unwrap();
        fs::copy(Path::new(T9).join("graph.json"), &graph).unwrap();
        let later = SystemTime::now() + Duration::from_secs(60);
        File::options().write(true).open(&graph).unwrap().set_modified(later).unwrap();
    }
    dir
}

#[test]
fn without_a_graph_the_prefix_is_the_built_in_one_byte_for_byte() {
    let dir = project(false);
    let config = Config::default();
    let catalog = catalog_with_code(dir.path(), &config).unwrap().sanitized(&Redactor::default()).unwrap();
    let without = Prefix::new(&config);
    let prefix = Prefix::with_catalog(&config, &catalog);
    assert_eq!(prefix, without);
    assert_eq!(prefix.hash, without.hash);
    assert!(!prefix.system[0].text.contains("code."), "{}", prefix.system[0].text);

    let graph = project(true);
    let catalog = catalog_with_code(graph.path(), &config).unwrap().sanitized(&Redactor::default()).unwrap();
    let with = Prefix::with_catalog(&config, &catalog);
    assert_ne!(with.hash, without.hash);
    assert!(with.system[0].text.contains("exports(args"), "{}", with.system[0].text);
}

#[test]
fn a_script_answers_t9_through_the_agent_loop() {
    let dir = project(true);
    let config = Config::default();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let code =
        "const r = await tools.code.exports({ unreferenced: true, file: 'src/gen' }); text(r.exports.length);";
    let provider = Fake {
        replies: Mutex::new(
            vec![
                reply(
                    "",
                    vec![ToolUse {
                        id: "t1".into(),
                        name: "codemode".into(),
                        input: json!({ "code": code }),
                        invalid: None,
                    }],
                    StopReason::ToolUse,
                ),
                reply("done", vec![], StopReason::EndTurn),
            ]
            .into(),
        ),
        seen: seen.clone(),
    };
    let agent = Agent::new(Box::new(provider), Box::new(QuickJs))
        .with_code_graph_parsing_in_process(dir.path(), &config)
        .unwrap();
    let task = Task {
        prompt: "which exports are unused",
        project_root: dir.path(),
        config: &config,
        session: false,
    };
    let report = agent.run(&task, &AtomicBool::new(false), &mut |_| {});
    assert_eq!(report.error, None);
    let requests = seen.lock().unwrap();
    let result: Vec<&str> = requests[1]
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert!(result.iter().any(|c| c.ends_with("\n36")), "{result:?}");
    let audit = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    let line: Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
    assert_eq!(line["function"], "code.exports");
    assert_eq!(line["outcome"], "ok");
}

/// What a script that asks `code.exports` for one file gets back through the agent loop, as the model reads it.
fn answer_through_the_agent(dir: &Path) -> String {
    let config = Config::default();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let code = "try { const r = await tools.code.exports({ file: 'src/gen' }); text('answered ' + r.exports.length); } \
                catch (e) { text('failed ' + e.message + ' / ' + (e.hint ?? '')); }";
    let provider = Fake {
        replies: Mutex::new(
            vec![
                reply(
                    "",
                    vec![ToolUse {
                        id: "t1".into(),
                        name: "codemode".into(),
                        input: json!({ "code": code }),
                        invalid: None,
                    }],
                    StopReason::ToolUse,
                ),
                reply("done", vec![], StopReason::EndTurn),
            ]
            .into(),
        ),
        seen: seen.clone(),
    };
    let agent = Agent::new(Box::new(provider), Box::new(QuickJs))
        .with_code_graph_parsing_in_process(dir, &config)
        .unwrap();
    let task =
        Task { prompt: "which exports are unused", project_root: dir, config: &config, session: false };
    let report = agent.run(&task, &AtomicBool::new(false), &mut |_| {});
    assert_eq!(report.error, None);
    let requests = seen.lock().unwrap();
    let results: Vec<&str> = requests[1]
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    results.join("\n")
}

/// The T9 project whose graph was made just now, after its `tsconfig.json`; `ader` says whether `.ader` was there.
fn built_just_now(ader: bool) -> tempfile::TempDir {
    let dir = project(true);
    if ader {
        fs::create_dir(dir.path().join(".ader")).unwrap();
    }
    fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    File::options().write(true).open(&graph).unwrap().set_modified(SystemTime::now()).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    dir
}

#[test]
fn a_config_deleted_after_the_build_is_stale_through_the_agent_whether_or_not_ader_was_there() {
    // Nothing changed, and `.ader` was made by the project's first run before the graph: fresh.
    let dir = built_just_now(true);
    let result = answer_through_the_agent(dir.path());
    assert!(result.contains("answered"), "{result}");
    // The config goes, a moment after the agent made its state directory, and long before that.
    for wait in [140, 1200] {
        let dir = built_just_now(true);
        fs::remove_file(dir.path().join("tsconfig.json")).unwrap();
        std::thread::sleep(Duration::from_millis(wait));
        let result = answer_through_the_agent(dir.path());
        assert!(
            result.contains("out of date") && result.contains("rebuild with `draht-tools kg build`"),
            "{wait}: {result}"
        );
    }
    // No `.ader` before the build: the agent makes it after, which is a change of the project's directory.
    let dir = built_just_now(false);
    fs::remove_file(dir.path().join("tsconfig.json")).unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    let result = answer_through_the_agent(dir.path());
    assert!(
        result.contains("out of date") && result.contains("rebuild with `draht-tools kg build`"),
        "{result}"
    );
    let dir = built_just_now(false);
    let result = answer_through_the_agent(dir.path());
    assert!(
        result.contains("out of date") && result.contains("rebuild with `draht-tools kg build`"),
        "{result}"
    );
}
