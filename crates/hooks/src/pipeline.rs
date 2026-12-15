//! The fixed order around every host call.

use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use ader_config::Hooks;
use ader_engine::HostError;
use serde::Serialize;
use serde_json::{json, Value};

use crate::audit::{now_rfc3339, sanitize_args, AuditEntry, AuditLog, Outcome};
use crate::redact::Redactor;
use crate::state::TaskSpills;

/// A string field of a result that `truncate` may cut.
#[derive(Debug, Clone, Copy)]
pub struct TruncateField<'a> {
    pub field: &'a str,
    /// Prefix of the `omitted_bytes` and `full_output` keys reported for this field.
    pub prefix: &'a str,
}

/// What the pipeline needs to know about one call besides the closures.
#[derive(Debug)]
pub struct Call<'a> {
    /// Dotted function name, e.g. `"fs.read"`.
    pub function: &'a str,
    /// Compact arguments for the audit log. Must not contain file contents.
    pub log_args: Value,
    /// Result fields that are cut when larger than `hooks.truncate_kb`. Empty: never cut.
    pub truncate: &'a [TruncateField<'a>],
}

/// Most calls kept for [`Pipeline::take_calls`]; later ones are only counted. A script that
/// makes millions of calls must not grow this buffer without bound.
pub const MAX_PENDING_CALLS: usize = 10_000;

/// One finished host call, for the front end's event stream. Arguments are sanitized and
/// redacted exactly like the audit log's.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HostCall {
    pub function: String,
    pub args: Value,
    pub outcome: Outcome,
    /// `policy`, `budget` or `deny` when the call was blocked by a violation.
    pub violation: Option<String>,
    /// Rule of the violation, e.g. `allow.write`.
    pub rule: Option<String>,
    pub duration_ms: u64,
}

/// Calls made since the last [`Pipeline::take_calls`].
#[derive(Debug, Default)]
struct Pending {
    calls: Vec<HostCall>,
    dropped: u64,
}

/// Runs host calls in this order: policy, budget, function, redact, truncate, log.
/// The order is fixed and not configurable.
#[derive(Debug)]
pub struct Pipeline {
    spills: TaskSpills,
    redactor: Redactor,
    log: Option<AuditLog>,
    truncate_bytes: usize,
    pending: Mutex<Pending>,
}

impl Pipeline {
    /// `project_root` is where cut output is saved (`.ader/tmp/`).
    pub fn new(project_root: &Path, redactor: Redactor, log: Option<AuditLog>, truncate_kb: u64) -> Self {
        let truncate_bytes = usize::try_from(truncate_kb.saturating_mul(1024)).unwrap_or(usize::MAX);
        Self {
            spills: TaskSpills::new(project_root),
            redactor,
            log,
            truncate_bytes,
            pending: Mutex::default(),
        }
    }

    /// Builds the pipeline from `[hooks]`; `hooks.log = false` disables the audit log.
    pub fn from_config(project_root: &Path, hooks: &Hooks, redactor: Redactor) -> Self {
        let log = hooks.log.then(|| AuditLog::new(project_root));
        Self::new(project_root, redactor, log, hooks.truncate_kb)
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub fn spills(&self) -> &TaskSpills {
        &self.spills
    }

    /// Why the audit log is off for this run, if it is (see [`AuditLog::disabled`]).
    pub fn audit_error(&self) -> Option<String> {
        self.log.as_ref()?.disabled()
    }

    /// The calls finished since the last call of this method, oldest first, and how many more
    /// were not kept because [`MAX_PENDING_CALLS`] was reached.
    pub fn take_calls(&self) -> (Vec<HostCall>, u64) {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let pending = std::mem::take(&mut *pending);
        (pending.calls, pending.dropped)
    }

    /// The `hooks.truncate_kb` cap in bytes.
    pub fn truncate_bytes(&self) -> usize {
        self.truncate_bytes
    }

    /// `policy` checks the hard limits and parses the arguments into `P`; `budget` checks the
    /// budgets for it; `body` is the function itself. The first error wins and later steps do
    /// not run. The error or result is redacted, results are truncated, and the call is logged
    /// whatever the outcome.
    pub fn run<P>(
        &self,
        call: &Call<'_>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        let started = Instant::now();
        let outcome = policy().and_then(|p| budget(&p).map(|()| p)).and_then(body);
        let outcome = match outcome {
            Ok(mut value) => {
                self.redactor.redact_value(&mut value);
                self.truncate(&mut value, call.truncate).map(|()| value)
            }
            Err(err) => Err(self.redact_error(err)),
        };
        self.log_call(call, &outcome, started);
        outcome
    }

    fn redact_error(&self, mut err: HostError) -> HostError {
        err.message = self.redactor.redact_str(&err.message).into_owned();
        for value in err.fields.values_mut() {
            self.redactor.redact_value(value);
        }
        err
    }

    fn truncate(&self, value: &mut Value, fields: &[TruncateField<'_>]) -> Result<(), HostError> {
        for f in fields {
            truncate_field(value, f.field, f.prefix, self.truncate_bytes, &self.spills).map_err(|e| {
                HostError::new(format!("could not save the full output of `{}`: {e}", f.field))
            })?;
        }
        Ok(())
    }

    fn log_call(&self, call: &Call<'_>, outcome: &Result<Value, HostError>, started: Instant) {
        let (kind, violation, rule, result_bytes) = match outcome {
            Ok(value) => (Outcome::Ok, None, None, serde_json::to_vec(value).map_or(0, |b| b.len() as u64)),
            Err(e) if e.name == "Violation" => {
                let text = |key: &str| e.fields.get(key).and_then(Value::as_str).map(str::to_owned);
                (Outcome::Violation, text("kind"), text("rule"), 0)
            }
            Err(_) => (Outcome::Error, None, None, 0),
        };
        let args = sanitize_args(&call.log_args, &self.redactor);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        {
            let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if pending.calls.len() < MAX_PENDING_CALLS {
                pending.calls.push(HostCall {
                    function: call.function.to_owned(),
                    args: args.clone(),
                    outcome: kind,
                    violation,
                    rule: rule.clone(),
                    duration_ms,
                });
            } else {
                pending.dropped += 1;
            }
        }
        let Some(log) = &self.log else { return };
        log.record(&AuditEntry {
            time: now_rfc3339(),
            function: call.function.to_owned(),
            args,
            outcome: kind,
            rule,
            duration_ms,
            result_bytes,
        });
    }
}

/// Cuts `result[field]` to `max_bytes` (at a UTF-8 boundary) when it is longer. The complete
/// value goes to a file in `<project_root>/.ader/tmp/` and the result gets `truncated: true`,
/// `<prefix>omitted_bytes` and `<prefix>full_output` (the file's path relative to the project
/// root, readable with `fs.read`). No note is added to the text itself.
pub fn truncate_field(
    result: &mut Value,
    field: &str,
    prefix: &str,
    max_bytes: usize,
    spills: &TaskSpills,
) -> io::Result<()> {
    let Some(map) = result.as_object_mut() else { return Ok(()) };
    let Some(Value::String(text)) = map.get_mut(field) else { return Ok(()) };
    if text.len() <= max_bytes {
        return Ok(());
    }
    let (mut file, path) = spills.create_file()?;
    file.write_all(text.as_bytes())?;
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let omitted = text.len() - cut;
    text.truncate(cut);
    map.insert("truncated".into(), json!(true));
    map.insert(format!("{prefix}omitted_bytes"), json!(omitted));
    map.insert(format!("{prefix}full_output"), json!(path));
    Ok(())
}
