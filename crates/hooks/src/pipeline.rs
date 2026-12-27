//! The fixed order around every host call.

use std::borrow::Cow;
use std::cell::RefCell;
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use ader_config::Hooks;
use ader_engine::HostError;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::audit::{now_rfc3339, recorded, sanitize_args, AuditEntry, AuditLog, Outcome};
use crate::redact::Redactor;
use crate::state::TaskSpills;
use crate::{Violation, ViolationKind};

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
    /// For a result that must not be cut (a list whose parts would silently go missing): the hint of
    /// the violation raised when the redacted, serialized result is over `hooks.truncate_kb`.
    pub refuse_over_limit: Option<&'a str>,
}

/// Longest `field` and `prefix` of a [`TruncateField`] that is accepted.
const MAX_DESCRIPTOR_BYTES: usize = 128;

/// When a call gives up, and the invocation number it already has.
pub struct Until<'s> {
    /// True once the task's deadline passed or it was cancelled.
    pub stop: &'s dyn Fn() -> bool,
    /// The number from [`Pipeline::next_seq`]; `None`: the call takes the next one on entry.
    pub seq: Option<u64>,
}

/// How a call is run: when to give up, and whether its function is ader's own.
#[derive(Clone, Copy)]
struct Origin<'s> {
    stop: &'s dyn Fn() -> bool,
    seq: Option<u64>,
    host_made: bool,
    /// More arguments for the log.
    noted: Option<&'s RefCell<Map<String, Value>>>,
}

/// Most calls kept for [`Pipeline::take_calls`]; later ones are only counted. A script that
/// makes millions of calls must not grow this buffer without bound.
pub const MAX_PENDING_CALLS: usize = 10_000;

/// One finished host call, for the front end's event stream. Arguments are sanitized and
/// redacted exactly like the audit log's.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HostCall {
    /// Invocation number of the call, from 1, as in the audit record; events are in completion order.
    pub seq: Value,
    pub function: String,
    pub args: Value,
    pub outcome: Outcome,
    /// `policy`, `budget`, `deny` or `changed` when the call was blocked by a violation.
    pub violation: Option<String>,
    /// Rule of the violation, e.g. `allow.write`.
    pub rule: Option<String>,
    /// A number, or `[redacted]` where the number would spell a secret.
    pub duration_ms: Value,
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
    /// Last invocation number handed out.
    last_seq: AtomicU64,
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
            last_seq: AtomicU64::new(0),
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

    /// A permission problem that did not stop audit logging, once per task.
    pub fn take_audit_warning(&self) -> Option<String> {
        self.log.as_ref()?.take_permissions_warning()
    }

    /// The calls finished since the last call of this method, oldest first, and how many more
    /// were not kept because [`MAX_PENDING_CALLS`] was reached.
    pub fn take_calls(&self) -> (Vec<HostCall>, u64) {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let pending = std::mem::take(&mut *pending);
        (pending.calls, pending.dropped)
    }

    /// The next invocation number, from 1. Numbers never repeat. A front end that knows the order
    /// calls were made in (the engine) takes them in that order and passes each to
    /// [`Pipeline::run_numbered`] or [`Pipeline::run_prepared_until`] (in [`Until`]); a call given none takes the
    /// next one when it enters the pipeline.
    pub fn next_seq(&self) -> u64 {
        self.last_seq.fetch_add(1, Ordering::SeqCst) + 1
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
        self.run_numbered(None, call, policy, budget, body)
    }

    /// [`Pipeline::run`] for a call that already has its invocation number (`None`: it gets the
    /// next one now).
    pub fn run_numbered<P>(
        &self,
        seq: Option<u64>,
        call: &Call<'_>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        self.run_noted(seq, call, &RefCell::default(), policy, budget, body)
    }

    /// [`Pipeline::run_numbered`] for a function that knows only at its end what belongs into the audit log: what is in
    /// `noted` then is added to the arguments.
    pub fn run_noted<P>(
        &self,
        seq: Option<u64>,
        call: &Call<'_>,
        noted: &RefCell<Map<String, Value>>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        let prepare = || {
            Ok(Prepared { log_args: call.log_args.clone(), truncate: call.truncate, refuse_over_limit: None })
        };
        // The function is the host's own: the metadata it already put in the result is its own.
        self.run_inner(
            call.function,
            prepare,
            policy,
            budget,
            body,
            Origin { stop: &|| false, seq, host_made: true, noted: Some(noted) },
        )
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
        self.run_prepared_until(function, prepare, policy, budget, body, Until { stop: &|| false, seq: None })
    }

    /// [`Pipeline::run_prepared`] that gives up once `stop` returns true (the task's deadline passed
    /// or it was cancelled): checked before the result is processed and while a cut result is
    /// written to its file. The result is then dropped, a partial file deleted, and the call fails
    /// (and is logged) like any other.
    pub fn run_prepared_until<'a, P>(
        &self,
        function: &str,
        prepare: impl FnOnce() -> Result<Prepared<'a>, HostError>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P) -> Result<Value, HostError>,
        until: Until<'_>,
    ) -> Result<Value, HostError> {
        let Until { stop, seq } = until;
        self.run_inner(
            function,
            prepare,
            policy,
            budget,
            body,
            Origin { stop, seq, host_made: false, noted: None },
        )
    }

    /// `host_made`: the function is ader's own, so truncation metadata in its result is the
    /// host's and is kept; otherwise the function's source is untrusted and the host's cuts replace
    /// any such keys it supplied.
    fn run_inner<'a, P>(
        &self,
        function: &str,
        prepare: impl FnOnce() -> Result<Prepared<'a>, HostError>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P) -> Result<Value, HostError>,
        how: Origin<'_>,
    ) -> Result<Value, HostError> {
        let Origin { stop, seq, host_made, noted } = how;
        let seq = seq.unwrap_or_else(|| self.next_seq());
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
            Ok(_) if stop() => Err(self.redact_error(stopped())),
            Ok(mut value) => {
                self.redactor.redact_value(&mut value);
                let truncate = prepared.as_ref().map_or(&[][..], |p| p.truncate);
                let refuse = prepared.as_ref().and_then(|p| p.refuse_over_limit);
                // Redacting a large result takes time: a result is not returned as a success
                // after the deadline or a cancel, whichever step it was reached in.
                match refuse
                    .map_or(Ok(()), |hint| self.refuse_oversized(function, &value, hint))
                    .and_then(|()| self.truncate(&mut value, truncate, stop, host_made))
                {
                    Ok(()) if stop() => Err(self.redact_error(stopped())),
                    Ok(()) => Ok(value),
                    Err(err) => Err(self.redact_error(err)),
                }
            }
            Err(err) => Err(self.redact_error(err)),
        };
        let mut log_args = prepared.map_or(Value::Null, |p| p.log_args);
        if let (Value::Object(args), Some(noted)) = (&mut log_args, noted) {
            args.append(&mut noted.take());
        }
        self.log_call(seq, function, log_args, &outcome, started);
        outcome
    }

    /// Logs something that happened inside a call and is not a call itself (a network connection), with a
    /// number of its own. `args` are sanitized like those of a call.
    pub fn record(&self, function: &str, args: Value, outcome: &Result<Value, HostError>, started: Instant) {
        self.log_call(self.next_seq(), function, args, outcome, started);
    }

    /// The size is that of the final result: redaction can make it longer than what the function built.
    fn refuse_oversized(&self, function: &str, value: &Value, hint: &str) -> Result<(), HostError> {
        let size = serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len());
        if size <= self.truncate_bytes {
            return Ok(());
        }
        let kb = (self.truncate_bytes / 1024) as u64;
        Err(Violation {
            kind: ViolationKind::Budget,
            rule: "hooks.truncate_kb".into(),
            limit: Some(kb),
            used: Some(size.div_ceil(1024) as u64),
            message: format!(
                "the result of `{}` is {size} bytes, over the limit of {kb} KB, and it is never cut",
                self.safe(function)
            ),
            hint: hint.into(),
        }
        .into())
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

    fn truncate(
        &self,
        value: &mut Value,
        fields: &[TruncateField<'_>],
        stop: &dyn Fn() -> bool,
        host_made: bool,
    ) -> Result<(), HostError> {
        // When any field is cut, the metadata the host reports is the host's alone: every reserved
        // key a provider supplied, of every field, goes, and the cuts below set what is true.
        let cuts = |value: &Value| {
            fields.iter().any(|f| {
                let field = self.redactor.redact_str(f.field);
                value.get(&*field).and_then(Value::as_str).is_some_and(|t| t.len() > self.truncate_bytes)
            })
        };
        if !host_made && cuts(value) {
            if let Some(map) = value.as_object_mut() {
                map.remove("truncated");
                for f in fields {
                    map.remove(&format!("{}omitted_bytes", f.prefix));
                    map.remove(&format!("{}full_output", f.prefix));
                }
            }
        }
        for f in fields {
            // Redaction has already renamed result keys that held a secret, so find the field under
            // the name it has now; looking for the raw name would leave it uncut.
            let field = self.redactor.redact_str(f.field);
            truncate_field_until(value, &field, f.prefix, self.truncate_bytes, &self.spills, stop).map_err(
                |e| match e.kind() {
                    io::ErrorKind::Interrupted => stopped(),
                    _ => HostError::new(format!("could not save the full output of `{field}`: {e}")),
                },
            )?;
            // The generated count is a number a script reads, so a secret may not be spelled by it.
            let omitted = format!("{}omitted_bytes", f.prefix);
            if let Some(count) = value.as_object_mut().and_then(|map| map.get_mut(&omitted)) {
                self.redactor.redact_value(count);
            }
        }
        Ok(())
    }

    fn log_call(
        &self,
        seq: u64,
        function: &str,
        log_args: Value,
        outcome: &Result<Value, HostError>,
        started: Instant,
    ) {
        let (kind, violation, rule, result_bytes) = match outcome {
            Ok(value) => (Outcome::Ok, None, None, serde_json::to_vec(value).map_or(0, |b| b.len() as u64)),
            Err(e) if e.name == "Violation" => {
                let text = |key: &str| e.fields.get(key).and_then(Value::as_str).map(str::to_owned);
                (Outcome::Violation, text("kind"), text("rule"), 0)
            }
            Err(_) => (Outcome::Error, None, None, 0),
        };
        let args = sanitize_args(&log_args, &self.redactor);
        let entry = AuditEntry {
            time: now_rfc3339(),
            seq,
            // The name is a catalog identifier, which a catalog never builds from a secret; this
            // does not rely on that.
            function: self.safe(function).into_owned(),
            args,
            outcome: kind,
            rule,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            result_bytes,
        };
        let recorded = recorded(&entry, &self.redactor);
        // One lock for both streams: parallel calls finish in any order, and the event and the audit
        // line of a call must take the same place in both.
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // The front end gets the call as the audit log records it, after the last redaction,
        // whether or not the log is on.
        if let Some(recorded) = recorded {
            if pending.calls.len() < MAX_PENDING_CALLS {
                pending.calls.push(HostCall {
                    seq: recorded["seq"].clone(),
                    function: recorded["function"].as_str().unwrap_or_default().to_owned(),
                    args: recorded["args"].clone(),
                    outcome: kind,
                    violation: violation.map(|v| self.safe(&v).into_owned()),
                    rule: recorded["rule"].as_str().map(str::to_owned),
                    duration_ms: recorded["duration_ms"].clone(),
                });
            } else {
                pending.dropped += 1;
            }
        }
        if let Some(log) = &self.log {
            log.record_with(&entry, &self.redactor);
        }
    }
}

impl Drop for Pipeline {
    /// Removes the task's output directory; what could not be removed goes to the audit log as one
    /// `@cleanup` line each, written through the held project root and never by path, and to stderr
    /// when there is no log or it cannot take the line, so a file left behind is never silent.
    /// Secrets are redacted on both paths.
    fn drop(&mut self) {
        let first = self.last_seq.load(Ordering::SeqCst) + 1;
        for (offset, problem) in self
            .spills
            .cleanup_with(&|text| self.redactor.redact_str(text).into_owned())
            .into_iter()
            .enumerate()
        {
            let problem = self.redactor.redact_str(&problem).into_owned();
            let written = self.log.as_ref().zip(self.spills.root_fd()).is_some_and(|(log, root)| {
                log.record_at(
                    &AuditEntry {
                        time: now_rfc3339(),
                        seq: first + offset as u64,
                        function: "@cleanup".into(),
                        args: json!({ "error": problem }),
                        outcome: Outcome::Error,
                        rule: None,
                        duration_ms: 0,
                        result_bytes: 0,
                    },
                    &self.redactor,
                    root,
                )
            });
            if !written {
                // Not `eprintln!`: that panics when stderr fails, and this runs in `Drop`.
                let _ = writeln!(std::io::stderr(), "ader: cleaning up the task's output files: {problem}");
            }
        }
    }
}

fn stopped() -> HostError {
    HostError::new("the script deadline passed or the task was cancelled; the result was dropped")
}

/// A spill file is written in pieces of this size, checking the stop signal between them.
const SPILL_CHUNK: usize = 64 * 1024;

/// Cuts `result[field]` to `max_bytes` (at a UTF-8 boundary) when it is longer. The complete
/// value goes to a file in `<project_root>/.ader/tmp/` and the result gets `truncated: true`,
/// `<prefix>omitted_bytes` and `<prefix>full_output` (the file's path relative to the project
/// root, readable with `fs.read`). No note is added to the text itself. When the task's spill
/// budget has no room for the file, the text is cut without `full_output`.
pub fn truncate_field(
    result: &mut Value,
    field: &str,
    prefix: &str,
    max_bytes: usize,
    spills: &TaskSpills,
) -> io::Result<()> {
    truncate_field_until(result, field, prefix, max_bytes, spills, &|| false)
}

/// [`truncate_field`] that fails with [`io::ErrorKind::Interrupted`] once `stop` returns true,
/// checked before the file is created and between its pieces. A partial file is deleted and its
/// budget given back only when the deletion succeeded.
pub fn truncate_field_until(
    result: &mut Value,
    field: &str,
    prefix: &str,
    max_bytes: usize,
    spills: &TaskSpills,
    stop: &dyn Fn() -> bool,
) -> io::Result<()> {
    let Some(map) = result.as_object_mut() else { return Ok(()) };
    let Some(Value::String(text)) = map.get_mut(field) else { return Ok(()) };
    if text.len() <= max_bytes {
        return Ok(());
    }
    let interrupted = || io::Error::new(io::ErrorKind::Interrupted, "stopped");
    if stop() {
        return Err(interrupted());
    }
    let size = text.len() as u64;
    let saved = if spills.budget().reserve(size) {
        Some(write_spill(text.as_bytes(), size, spills, stop)?)
    } else {
        None
    };
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let omitted = text.len() - cut;
    text.truncate(cut);
    map.insert("truncated".into(), json!(true));
    map.insert(format!("{prefix}omitted_bytes"), json!(omitted));
    // Only the host says where the full text is; a key of the provider's own is never kept.
    let full_output = format!("{prefix}full_output");
    match saved {
        Some(path) => map.insert(full_output, json!(path)),
        None => map.remove(&full_output),
    };
    Ok(())
}

/// Writes `bytes` to a new spill file whose `size` is already reserved in the task's budget; the
/// file's path relative to the project root.
fn write_spill(bytes: &[u8], size: u64, spills: &TaskSpills, stop: &dyn Fn() -> bool) -> io::Result<String> {
    let (mut file, path) = match spills.create_file() {
        Ok(created) => created,
        Err(e) => {
            spills.budget().release(size);
            return Err(e);
        }
    };
    let written = bytes.chunks(SPILL_CHUNK).try_for_each(|chunk| {
        if stop() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        file.write_all(chunk)
    });
    match written {
        Ok(()) => Ok(path),
        Err(e) => {
            if spills.remove_file(&path, &file) {
                spills.budget().release(size);
            }
            Err(e)
        }
    }
}
