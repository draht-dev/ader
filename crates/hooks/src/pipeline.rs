//! The fixed order around every host call.

use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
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

/// A disk budget that spill files are charged to, shared by everything that writes them.
pub trait SpillCharge: Send + Sync + std::fmt::Debug {
    /// Takes `bytes` of the budget if that many are left; all or nothing.
    fn reserve(&self, bytes: u64) -> bool;
    /// Gives back bytes taken by `reserve` that were not written.
    fn release(&self, bytes: u64);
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
    spills: TaskSpills,
    redactor: Redactor,
    log: Option<AuditLog>,
    truncate_bytes: usize,
    spill_charge: Option<Arc<dyn SpillCharge>>,
}

impl Pipeline {
    /// `project_root` is where cut output is saved (`.ader/tmp/`).
    pub fn new(project_root: &Path, redactor: Redactor, log: Option<AuditLog>, truncate_kb: u64) -> Self {
        let truncate_bytes = usize::try_from(truncate_kb.saturating_mul(1024)).unwrap_or(usize::MAX);
        Self { spills: TaskSpills::new(project_root), redactor, log, truncate_bytes, spill_charge: None }
    }

    /// Builds the pipeline from `[hooks]`; `hooks.log = false` disables the audit log.
    pub fn from_config(project_root: &Path, hooks: &Hooks, redactor: Redactor) -> Self {
        let log = hooks.log.then(|| AuditLog::new(project_root));
        Self::new(project_root, redactor, log, hooks.truncate_kb)
    }

    /// Charges the files written when a result is cut to `charge`. A result that is cut when the
    /// budget has no room is still shortened, but its full text is not kept.
    pub fn set_spill_charge(&mut self, charge: Arc<dyn SpillCharge>) {
        self.spill_charge = Some(charge);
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
            truncate_field_charged(
                value,
                f.field,
                f.prefix,
                self.truncate_bytes,
                &self.spills,
                self.spill_charge.as_deref(),
            )
            .map_err(|e| HostError::new(format!("could not save the full output of `{}`: {e}", f.field)))?;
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
        let args = sanitize_args(&call.log_args, &self.redactor);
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
    truncate_field_charged(result, field, prefix, max_bytes, spills, None)
}

/// [`truncate_field`] that charges the spill file to `charge`. When the budget has no room the
/// text is cut all the same, with `truncated` and `omitted_bytes` but no `full_output`.
pub fn truncate_field_charged(
    result: &mut Value,
    field: &str,
    prefix: &str,
    max_bytes: usize,
    spills: &TaskSpills,
    charge: Option<&dyn SpillCharge>,
) -> io::Result<()> {
    cut_and_spill(result, field, prefix, max_bytes, spills, charge, |file, bytes| file.write_all(bytes))
}

/// The work of [`truncate_field_charged`], with the file write injectable for tests.
fn cut_and_spill(
    result: &mut Value,
    field: &str,
    prefix: &str,
    max_bytes: usize,
    spills: &TaskSpills,
    charge: Option<&dyn SpillCharge>,
    write: impl FnOnce(&mut std::fs::File, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let Some(map) = result.as_object_mut() else { return Ok(()) };
    let Some(Value::String(text)) = map.get_mut(field) else { return Ok(()) };
    if text.len() <= max_bytes {
        return Ok(());
    }
    let size = text.len() as u64;
    let kept = charge.is_none_or(|c| c.reserve(size));
    let path = if kept {
        let outcome = spills.create_file().map_err(|e| (e, None)).and_then(|(mut file, path)| {
            match write(&mut file, text.as_bytes()) {
                Ok(()) => Ok(path),
                Err(e) => Err((e, Some(path))),
            }
        });
        match outcome {
            Ok(path) => Some(path),
            Err((e, partial)) => {
                // A partly written file would hold bytes the refund no longer accounts for; one that
                // cannot be deleted keeps its reservation.
                let gone = partial.is_none_or(|path| spills.remove_file(&path));
                if let (true, Some(c)) = (gone, charge) {
                    c.release(size);
                }
                return Err(e);
            }
        }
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
    if let Some(path) = path {
        map.insert(format!("{prefix}full_output"), json!(path));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    #[derive(Debug)]
    struct Budget(AtomicU64);

    impl SpillCharge for Budget {
        fn reserve(&self, bytes: u64) -> bool {
            self.0.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(bytes)).is_ok()
        }

        fn release(&self, bytes: u64) {
            self.0.fetch_add(bytes, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_failed_spill_write_leaves_no_file_and_gives_the_budget_back() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let budget = Budget(AtomicU64::new(2400));
        for _ in 0..4 {
            let mut result = json!({ "stdout": "x".repeat(2400) });
            let failed =
                cut_and_spill(&mut result, "stdout", "", 1024, &spills, Some(&budget), |file, bytes| {
                    // Half of the bytes reach the disk before the write fails.
                    file.write_all(&bytes[..bytes.len() / 2])?;
                    Err(io::Error::other("disk full"))
                });
            assert!(failed.is_err());
        }
        let left: Vec<_> = std::fs::read_dir(spills.path().unwrap()).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(budget.0.load(Ordering::SeqCst), 2400);
    }
    /// The write fails and the file cannot be deleted (its directory is read-only): the bytes are
    /// still on disk, so they must stay charged. Without that the allowance can be exceeded.
    #[test]
    fn a_spill_file_that_cannot_be_deleted_keeps_its_reservation() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let spill_dir = spills.path().unwrap().to_owned();
        let on_disk = || -> u64 {
            std::fs::read_dir(&spill_dir).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum()
        };
        let allowance = 2400;
        let budget = Budget(AtomicU64::new(allowance));
        let fail_after_locking = |file: &mut std::fs::File, bytes: &[u8]| {
            file.write_all(bytes)?;
            std::fs::set_permissions(&spill_dir, std::fs::Permissions::from_mode(0o500))?;
            Err(io::Error::other("disk full"))
        };
        let mut result = json!({ "stdout": "x".repeat(1200) });
        let failed =
            cut_and_spill(&mut result, "stdout", "", 1024, &spills, Some(&budget), fail_after_locking);
        std::fs::set_permissions(&spill_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(failed.is_err());
        // Root ignores the mode, so there the file is gone and nothing is left to account for.
        let leaked = on_disk();
        assert_eq!(budget.0.load(Ordering::SeqCst), allowance - leaked);
        for _ in 0..5 {
            let mut result = json!({ "stdout": "x".repeat(1200) });
            let _ = cut_and_spill(&mut result, "stdout", "", 1024, &spills, Some(&budget), |file, bytes| {
                file.write_all(bytes)
            });
        }
        assert!(on_disk() <= allowance, "{} bytes on disk for an allowance of {allowance}", on_disk());
    }
}
