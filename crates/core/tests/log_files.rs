//! Both project logs are reopened for every line. Change one between two real host calls.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ader_config::Config;
use ader_core::{Agent, Event, Exit, Task};
use ader_engine::QuickJs;
use ader_hooks::{AuditEntry, AuditLog, Outcome};
use ader_llm::{LlmError, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage, UsageKnown};
use serde_json::json;

struct TwoScripts(AtomicUsize);

impl Provider for TwoScripts {
    fn send(
        &self,
        _: &Request,
        _: &AtomicBool,
        _: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        let turn = self.0.fetch_add(1, Ordering::Relaxed);
        let tool = ToolUse {
            id: format!("call{turn}"),
            name: "codemode".into(),
            input: json!({"code": "return await tools.fs.list({path: '.'})"}),
            invalid: None,
        };
        let mut reply = Response {
            id: format!("msg{turn}"),
            model: "claude-haiku-5-5".into(),
            blocks: vec![json!({"type": "text", "text": "done"})],
            text: "done".into(),
            tool_uses: vec![],
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
            known: UsageKnown::ALL,
            reported_cost_usd: None,
            total_tokens: None,
            cache_write_5m: 0,
            earlier_attempts: vec![],
        };
        if turn < 2 {
            reply.blocks = vec![json!({"type":"tool_use","id":tool.id,"name":tool.name,"input":tool.input})];
            reply.text.clear();
            reply.tool_uses.push(tool);
            reply.stop_reason = StopReason::ToolUse;
        }
        Ok(reply)
    }
}

enum Change {
    Mode(u32),
    HardLink,
}

fn check(name: &str, change: Change, between: bool) {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir_all(project.join(".ader")).unwrap();
    let log = project.join(".ader").join(name);
    let outside = dir.path().join("outside");
    fs::write(&log, "{}\n").unwrap();
    fs::set_permissions(&log, fs::Permissions::from_mode(0o600)).unwrap();
    let mut before = String::new();
    let mut change_log = || {
        before = fs::read_to_string(&log).unwrap();
        let mode = match change {
            Change::Mode(mode) => mode,
            Change::HardLink => {
                fs::hard_link(&log, &outside).unwrap();
                0o666 // Neither write to the other name nor chmod it.
            }
        };
        fs::set_permissions(&log, fs::Permissions::from_mode(mode)).unwrap();
    };
    if !between {
        change_log();
    }
    let agent = Agent::new(Box::new(TwoScripts(AtomicUsize::new(0))), Box::new(QuickJs));
    let task = Task { prompt: "go", project_root: &project, config: &Config::default(), session: true };
    let mut warnings = Vec::new();
    let report = agent.run(&task, &AtomicBool::new(false), &mut |event| match event {
        Event::ScriptFinished { index: 1, .. } if between => change_log(),
        Event::SessionError(message) if message.contains(name) => warnings.push(message),
        _ => {}
    });
    assert_eq!(report.exit, Exit::Ok);
    assert_eq!(report.turns, 3);
    assert_eq!(before.lines().count(), if between { 2 } else { 1 });
    match change {
        Change::HardLink => {
            assert_eq!(fs::read_to_string(&outside).unwrap(), before);
            assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o666);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
        }
        Change::Mode(_) => {
            assert_eq!(fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
            let after = fs::read_to_string(log).unwrap();
            assert!(after.starts_with(&before));
            assert_eq!(after.lines().count(), if name == "audit.jsonl" { 3 } else { 4 });
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }
}

macro_rules! log_tests {
    ($module:ident, $name:literal) => {
        mod $module {
            use super::*;

            #[test]
            fn hard_link() {
                check($name, Change::HardLink, false);
            }

            #[test]
            fn mode_0644() {
                check($name, Change::Mode(0o644), false);
            }

            #[test]
            fn mode_0666() {
                check($name, Change::Mode(0o666), false);
            }

            #[test]
            fn linked_between_lines() {
                check($name, Change::HardLink, true);
            }

            #[test]
            fn permissions_changed_between_lines() {
                check($name, Change::Mode(0o644), true);
            }
        }
    };
}

log_tests!(audit, "audit.jsonl");
log_tests!(costs, "costs.jsonl");

#[test]
fn private_audit_log_appends_every_line() {
    let dir = tempfile::tempdir().unwrap();
    let log = AuditLog::new(dir.path());
    for seq in 1..=101 {
        log.record(&AuditEntry {
            time: "2026-01-01T00:00:00Z".into(),
            seq,
            function: "fs.list".into(),
            args: json!({}),
            outcome: Outcome::Ok,
            rule: None,
            duration_ms: 0,
            result_bytes: 0,
        });
    }
    assert_eq!(fs::read_to_string(log.path()).unwrap().lines().count(), 101);
    assert_eq!(fs::metadata(log.path()).unwrap().permissions().mode() & 0o777, 0o600);
}
