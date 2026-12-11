//! The fixed order around every host call.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ader_config::Hooks;
use ader_engine::HostError;
use serde_json::{json, Value};

use crate::audit::{now_rfc3339, AuditEntry, AuditLog, Outcome};
use crate::redact::Redactor;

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

/// Runs host calls in this order: policy, budget, function, redact, truncate, log.
/// The order is fixed and not configurable.
#[derive(Debug)]
pub struct Pipeline {
    redactor: Redactor,
    log: Option<AuditLog>,
    truncate_bytes: usize,
}

impl Pipeline {
    pub fn new(redactor: Redactor, log: Option<AuditLog>, truncate_kb: u64) -> Self {
        let truncate_bytes = usize::try_from(truncate_kb.saturating_mul(1024)).unwrap_or(usize::MAX);
        Self { redactor, log, truncate_bytes }
    }

    /// Builds the pipeline from `[hooks]`; `hooks.log = false` disables the audit log.
    pub fn from_config(project_root: &std::path::Path, hooks: &Hooks, redactor: Redactor) -> Self {
        let log = hooks.log.then(|| AuditLog::new(project_root));
        Self::new(redactor, log, hooks.truncate_kb)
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
            truncate_field(value, f.field, f.prefix, self.truncate_bytes).map_err(|e| {
                HostError::new(format!("could not save the full output of `{}`: {e}", f.field))
            })?;
        }
        Ok(())
    }

    fn log_call(&self, call: &Call<'_>, outcome: &Result<Value, HostError>, started: Instant) {
        let Some(log) = &self.log else { return };
        let (kind, rule, result_bytes) = match outcome {
            Ok(value) => (Outcome::Ok, None, serde_json::to_vec(value).map_or(0, |b| b.len() as u64)),
            Err(e) if e.name == "Violation" => {
                (Outcome::Violation, e.fields.get("rule").and_then(Value::as_str).map(str::to_owned), 0)
            }
            Err(_) => (Outcome::Error, None, 0),
        };
        let mut args = call.log_args.clone();
        self.redactor.redact_value(&mut args);
        log.record(&AuditEntry {
            time: now_rfc3339(),
            function: call.function.to_owned(),
            args,
            outcome: kind,
            rule,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            result_bytes,
        });
    }
}

/// Cuts `result[field]` to `max_bytes` (at a UTF-8 boundary) when it is longer. The complete
/// value goes to a temp file and the result gets `truncated: true`, `<prefix>omitted_bytes`
/// and `<prefix>full_output`. No note is added to the text itself.
pub fn truncate_field(result: &mut Value, field: &str, prefix: &str, max_bytes: usize) -> io::Result<()> {
    let Some(map) = result.as_object_mut() else { return Ok(()) };
    let Some(Value::String(text)) = map.get_mut(field) else { return Ok(()) };
    if text.len() <= max_bytes {
        return Ok(());
    }
    let path = write_temp(text.as_bytes())?;
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let omitted = text.len() - cut;
    text.truncate(cut);
    map.insert("truncated".into(), json!(true));
    map.insert(format!("{prefix}omitted_bytes"), json!(omitted));
    map.insert(format!("{prefix}full_output"), json!(path.to_string_lossy()));
    Ok(())
}

fn write_temp(bytes: &[u8]) -> io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let name =
        format!("ader-output-{}-{nanos}-{}.txt", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    let path = std::env::temp_dir().join(name);
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    file.write_all(bytes)?;
    Ok(path)
}
