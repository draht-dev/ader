//! The fixed order around every host call.

use std::borrow::Cow;
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::time::Instant;

use ader_config::Hooks;
use ader_engine::HostError;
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

/// The parts of a [`Call`] that code outside the pipeline computes. Built inside the pipeline's
/// failure boundary by [`Pipeline::run_prepared`], so a failure while computing them is an
/// audited error of the call, not a crash.
#[derive(Debug)]
pub struct Prepared<'a> {
    pub log_args: Value,
    pub truncate: &'a [TruncateField<'a>],
}

/// Longest `field` and `prefix` of a [`TruncateField`] that is accepted.
const MAX_DESCRIPTOR_BYTES: usize = 128;

/// Runs host calls in this order: policy, budget, function, redact, truncate, log.
/// The order is fixed and not configurable.
#[derive(Debug)]
pub struct Pipeline {
    spills: TaskSpills,
    redactor: Redactor,
    log: Option<AuditLog>,
    truncate_bytes: usize,
}

impl Pipeline {
    /// `project_root` is where cut output is saved (`.ader/tmp/`).
    pub fn new(project_root: &Path, redactor: Redactor, log: Option<AuditLog>, truncate_kb: u64) -> Self {
        let truncate_bytes = usize::try_from(truncate_kb.saturating_mul(1024)).unwrap_or(usize::MAX);
        Self { spills: TaskSpills::new(project_root), redactor, log, truncate_bytes }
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
        let prepare = || Ok(Prepared { log_args: call.log_args.clone(), truncate: call.truncate });
        self.run_prepared(call.function, prepare, policy, budget, body)
    }

    /// Like [`Pipeline::run`], for a call whose audit arguments and truncation fields come from code
    /// the pipeline does not own (a tool provider). `prepare` runs first, inside the same
    /// boundary as the other steps: an error or a panic in it ends the call, which is logged
    /// with no arguments, and `policy`, `budget` and `body` do not run.
    pub fn run_prepared<'a, P>(
        &self,
        function: &str,
        prepare: impl FnOnce() -> Result<Prepared<'a>, HostError>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        let started = Instant::now();
        let mut prepared = None;
        // A panic is an error of this call, logged like any other; its payload may hold anything the
        // function saw, so only the function's name is reported.
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            prepared = Some(prepare()?);
            let truncate = prepared.as_ref().map_or(&[][..], |p| p.truncate);
            self.check_descriptors(truncate)?;
            let p = policy()?;
            budget(&p)?;
            body(p)
        }))
        .unwrap_or_else(|_| Err(HostError::new(format!("host function `{}` panicked", self.safe(function)))));
        let outcome = match outcome {
            Ok(mut value) => {
                self.redactor.redact_value(&mut value);
                let truncate = prepared.as_ref().map_or(&[][..], |p| p.truncate);
                match self.truncate(&mut value, truncate) {
                    Ok(()) => Ok(value),
                    Err(err) => Err(self.redact_error(err)),
                }
            }
            Err(err) => Err(self.redact_error(err)),
        };
        let log_args = prepared.map_or(Value::Null, |p| p.log_args);
        self.log_call(function, log_args, &outcome, started);
        outcome
    }

    fn safe<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.redactor.redact_str(text)
    }

    fn redact_error(&self, mut err: HostError) -> HostError {
        err.name = self.redactor.redact_str(&err.name).into_owned();
        err.message = self.redactor.redact_str(&err.message).into_owned();
        let mut fields = Value::Object(std::mem::take(&mut err.fields));
        self.redactor.redact_value(&mut fields);
        if let Value::Object(map) = fields {
            err.fields = map;
        }
        err
    }

    /// A descriptor decides the names of keys the script sees and of the key it cuts, so it must
    /// be well formed and must not spell a secret in the keys it generates.
    fn check_descriptors(&self, fields: &[TruncateField<'_>]) -> Result<(), HostError> {
        let ok = |f: &TruncateField<'_>| {
            !f.field.is_empty()
                && f.field.len() <= MAX_DESCRIPTOR_BYTES
                && f.prefix.len() <= MAX_DESCRIPTOR_BYTES
                && f.prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !self.redactor.contains_secret(&format!("{}omitted_bytes", f.prefix))
                && !self.redactor.contains_secret(&format!("{}full_output", f.prefix))
        };
        if fields.iter().all(ok) {
            Ok(())
        } else {
            Err(HostError::new("the tool declares an invalid truncation field, so the call was not run"))
        }
    }

    fn truncate(&self, value: &mut Value, fields: &[TruncateField<'_>]) -> Result<(), HostError> {
        for f in fields {
            // Redaction has already renamed result keys that held a secret, so find the field under
            // the name it has now; looking for the raw name would leave it uncut.
            let field = self.redactor.redact_str(f.field);
            truncate_field(value, &field, f.prefix, self.truncate_bytes, &self.spills)
                .map_err(|e| HostError::new(format!("could not save the full output of `{field}`: {e}")))?;
        }
        Ok(())
    }

    fn log_call(
        &self,
        function: &str,
        log_args: Value,
        outcome: &Result<Value, HostError>,
        started: Instant,
    ) {
        let Some(log) = &self.log else { return };
        let (kind, rule, result_bytes) = match outcome {
            Ok(value) => (Outcome::Ok, None, serde_json::to_vec(value).map_or(0, |b| b.len() as u64)),
            Err(e) if e.name == "Violation" => {
                (Outcome::Violation, e.fields.get("rule").and_then(Value::as_str).map(str::to_owned), 0)
            }
            Err(_) => (Outcome::Error, None, 0),
        };
        let args = sanitize_args(&log_args, &self.redactor);
        log.record(&AuditEntry {
            time: now_rfc3339(),
            // The name is a catalog identifier, which a catalog never builds from a secret; this
            // does not rely on that.
            function: self.safe(function).into_owned(),
            args,
            outcome: kind,
            rule,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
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
