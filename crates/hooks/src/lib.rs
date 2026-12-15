//! Hook pipeline and budgets around host functions. See draht-dev/ader#5.
//!
//! Every host call runs through [`Pipeline`]: policy, budget, the function, then redact,
//! truncate and log. A function returns complete data or a typed [`Violation`] or error.

mod audit;
mod pipeline;
mod redact;
mod state;

use std::sync::atomic::{AtomicU64, Ordering};

use ader_engine::HostError;
use serde::Serialize;
use serde_json::{json, Map, Value};

pub use audit::{now_rfc3339, AuditEntry, AuditLog, Outcome};
pub use pipeline::{truncate_field, Call, HostCall, Pipeline, TruncateField, MAX_PENDING_CALLS};
pub use redact::{env_secrets, is_secret_name, Redactor, MARKER};
pub use state::{open_nonblocking, open_regular, spill_dir, state_dir, TaskSpills};

/// Why a host call was refused. Reaches the script as a thrown error with exactly these fields.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Violation {
    pub kind: ViolationKind,
    /// The rule that fired, e.g. `"budget.max_file_kb"` or `"allow.write"`.
    pub rule: String,
    pub limit: Option<u64>,
    pub used: Option<u64>,
    pub message: String,
    /// What the script can do instead, e.g. how to read a large file in parts.
    pub hint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ViolationKind {
    Budget,
    Policy,
    Deny,
}

impl From<Violation> for HostError {
    fn from(v: Violation) -> Self {
        let mut fields = Map::new();
        fields.insert("kind".into(), json!(v.kind));
        fields.insert("rule".into(), json!(v.rule));
        if let Some(limit) = v.limit {
            fields.insert("limit".into(), json!(limit));
        }
        if let Some(used) = v.used {
            fields.insert("used".into(), json!(used));
        }
        fields.insert("hint".into(), Value::String(v.hint));
        HostError { name: "Violation".into(), message: v.message, fields }
    }
}

/// State of a [`TokenBudget`] after counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetState {
    Ok,
    Exceeded,
}

/// Tokens (input plus output) of one task. The agent loop adds once per model response.
#[derive(Debug)]
pub struct TokenBudget {
    limit: u64,
    used: AtomicU64,
}

impl TokenBudget {
    pub fn new(limit: u64) -> Self {
        Self { limit, used: AtomicU64::new(0) }
    }

    /// Counts `tokens`. Using exactly the limit is still [`BudgetState::Ok`].
    pub fn add(&self, tokens: u64) -> BudgetState {
        let used = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |u| Some(u.saturating_add(tokens)))
            .map_or(u64::MAX, |before| before.saturating_add(tokens));
        if used > self.limit {
            BudgetState::Exceeded
        } else {
            BudgetState::Ok
        }
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;

    use super::*;

    fn violation() -> Violation {
        Violation {
            kind: ViolationKind::Policy,
            rule: "allow.write".into(),
            limit: None,
            used: Some(7),
            message: "no".into(),
            hint: "try x".into(),
        }
    }

    #[test]
    fn violation_becomes_host_error_with_fields() {
        let e = HostError::from(violation());
        assert_eq!(e.name, "Violation");
        assert_eq!(e.message, "no");
        assert_eq!(
            Value::Object(e.fields),
            json!({"kind": "policy", "rule": "allow.write", "used": 7, "hint": "try x"})
        );
    }

    #[test]
    fn token_budget_below_at_and_above_limit() {
        let b = TokenBudget::new(100);
        assert_eq!(b.add(99), BudgetState::Ok);
        assert_eq!(b.add(1), BudgetState::Ok);
        assert_eq!((b.used(), b.limit()), (100, 100));
        assert_eq!(b.add(1), BudgetState::Exceeded);
        assert_eq!(b.used(), 101);
    }

    fn pipeline(dir: &std::path::Path, truncate_kb: u64) -> Pipeline {
        Pipeline::new(
            dir,
            Redactor::new(["topsecret-value".to_string()]),
            Some(AuditLog::new(dir)),
            truncate_kb,
        )
    }

    fn log_lines(dir: &std::path::Path) -> Vec<Value> {
        let text = fs::read_to_string(dir.join(".ader/audit.jsonl")).unwrap();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn call<'a>(truncate: &'a [TruncateField<'a>]) -> Call<'a> {
        Call { function: "t.f", log_args: json!({"path": "p"}), truncate }
    }

    #[test]
    fn policy_block_skips_budget_and_body_and_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let steps = RefCell::new(Vec::new());
        let err = pipeline(dir.path(), 1)
            .run(
                &call(&[]),
                || {
                    steps.borrow_mut().push("policy");
                    Err::<(), _>(violation().into())
                },
                |()| {
                    steps.borrow_mut().push("budget");
                    Ok(())
                },
                |()| {
                    steps.borrow_mut().push("body");
                    Ok(json!(1))
                },
            )
            .unwrap_err();
        assert_eq!(err.name, "Violation");
        assert_eq!(*steps.borrow(), ["policy"]);
        let lines = log_lines(dir.path());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["outcome"], "violation");
        assert_eq!(lines[0]["rule"], "allow.write");
    }

    #[test]
    fn budget_block_skips_body() {
        let dir = tempfile::tempdir().unwrap();
        let ran = RefCell::new(false);
        let r = pipeline(dir.path(), 1).run(
            &call(&[]),
            || Ok(()),
            |()| Err(HostError::new("too big")),
            |()| {
                *ran.borrow_mut() = true;
                Ok(json!(1))
            },
        );
        assert!(r.is_err());
        assert!(!*ran.borrow());
        assert_eq!(log_lines(dir.path())[0]["outcome"], "error");
    }

    #[test]
    fn runs_in_order_and_redacts_before_truncating_and_logging() {
        let dir = tempfile::tempdir().unwrap();
        let steps = RefCell::new(Vec::new());
        let text = format!("{}topsecret-value{}", "a".repeat(1020), "b".repeat(3000));
        let fields = [TruncateField { field: "out", prefix: "" }];
        let pipeline = pipeline(dir.path(), 1);
        let result = pipeline
            .run(
                &call(&fields),
                || {
                    steps.borrow_mut().push("policy");
                    Ok(())
                },
                |()| {
                    steps.borrow_mut().push("budget");
                    Ok(())
                },
                |()| {
                    steps.borrow_mut().push("body");
                    Ok(json!({"out": text, "truncated": false}))
                },
            )
            .unwrap();
        assert_eq!(*steps.borrow(), ["policy", "budget", "body"]);
        assert_eq!(result["truncated"], true);
        // The secret straddles the 1 KiB cut; redacting first means no fragment of it survives.
        let kept = result["out"].as_str().unwrap();
        assert!(!kept.contains("topsecret"));
        let full_path = dir.path().join(result["full_output"].as_str().unwrap());
        assert!(result["full_output"].as_str().unwrap().starts_with(".ader/tmp/"));
        let full = fs::read_to_string(&full_path).unwrap();
        assert!(!full.contains("topsecret-value"));
        assert!(full.contains("[redacted]"));
        assert_eq!(result["omitted_bytes"].as_u64().unwrap() as usize, full.len() - kept.len());
        assert_eq!(log_lines(dir.path())[0]["outcome"], "ok");
        drop(pipeline);
        assert!(!full_path.exists());
    }

    #[test]
    fn errors_are_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = HostError::new("failed with topsecret-value");
        e.fields.insert("detail".into(), json!("topsecret-value"));
        let err = pipeline(dir.path(), 1)
            .run(&call(&[]), || Ok(()), |()| Ok(()), |()| Err::<Value, _>(e))
            .unwrap_err();
        assert_eq!(err.message, "failed with [redacted]");
        assert_eq!(err.fields["detail"], "[redacted]");
    }

    #[test]
    fn truncation_cuts_at_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let mut v = json!({"s": "ééé"});
        truncate_field(&mut v, "s", "", 3, &spills).unwrap();
        assert_eq!(v["s"], "é");
        assert_eq!(v["omitted_bytes"], 4);
        let mut small = json!({"s": "abc"});
        truncate_field(&mut small, "s", "", 3, &spills).unwrap();
        assert_eq!(small, json!({"s": "abc"}));
    }

    #[test]
    fn audit_log_disabled_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = ader_config::Hooks { log: false, truncate_kb: 1, hint: true };
        let p = Pipeline::from_config(dir.path(), &hooks, Redactor::default());
        p.run(&call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(1))).unwrap();
        assert!(!dir.path().join(".ader").exists());
    }

    #[test]
    fn finished_calls_are_handed_out_once_redacted_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = ader_config::Hooks { log: false, truncate_kb: 1, hint: true };
        let p = Pipeline::from_config(dir.path(), &hooks, Redactor::new(["topsecret-value".to_string()]));
        let secret = Call { function: "t.f", log_args: json!({"path": "topsecret-value"}), truncate: &[] };
        let blocked = p.run(&secret, || Err::<(), _>(violation().into()), |()| Ok(()), |()| Ok(json!(1)));
        assert!(blocked.is_err());
        let (calls, dropped) = p.take_calls();
        assert_eq!(dropped, 0);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args, json!({"path": MARKER}));
        assert_eq!(
            (calls[0].outcome, calls[0].violation.as_deref(), calls[0].rule.as_deref()),
            (Outcome::Violation, Some("policy"), Some("allow.write"))
        );
        // The buffer is emptied by taking, and a call past the cap is counted, not kept.
        assert_eq!(p.take_calls(), (Vec::new(), 0));
        for _ in 0..MAX_PENDING_CALLS + 3 {
            p.run(&call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(1))).unwrap();
        }
        let (calls, dropped) = p.take_calls();
        assert_eq!((calls.len(), dropped), (MAX_PENDING_CALLS, 3));
    }
}
