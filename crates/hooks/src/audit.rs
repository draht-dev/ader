//! Append-only audit log of host calls: `<project>/.ader/audit.jsonl`.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::OFlags;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::redact::Redactor;
use crate::state::state_dir;

/// One line of the audit log.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    /// RFC 3339, UTC.
    pub time: String,
    pub function: String,
    /// Compact arguments without file contents.
    pub args: Value,
    pub outcome: Outcome,
    /// Rule of the violation, if the call was blocked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    pub duration_ms: u64,
    /// Size of the serialized result; 0 when the call failed.
    pub result_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ok,
    Violation,
    Error,
}

/// Writes [`AuditEntry`] lines. The file and its directory are created on the first write.
#[derive(Debug)]
pub struct AuditLog {
    root: PathBuf,
    path: PathBuf,
    lock: Mutex<()>,
}

/// One entry is at most this many bytes of JSON; larger ones are logged without arguments.
pub const MAX_ENTRY_BYTES: usize = 4096;

impl AuditLog {
    pub fn new(project_root: &std::path::Path) -> Self {
        Self {
            root: project_root.to_path_buf(),
            path: project_root.join(".ader").join("audit.jsonl"),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Appends one line. Failures are ignored: a broken log must not fail the host call.
    /// Nothing is written when `.ader` or the log is a symlink.
    pub fn record(&self, entry: &AuditEntry) {
        let Ok(mut line) = serde_json::to_string(entry) else { return };
        if line.len() > MAX_ENTRY_BYTES {
            let mut slim = entry.clone();
            slim.args = json!({"omitted": "arguments too large to log"});
            let Ok(slim_line) = serde_json::to_string(&slim) else { return };
            line = slim_line;
        }
        line.push('\n');
        let _guard = self.lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state_dir(&self.root).is_err() {
            return;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&self.path);
        if let Ok(mut file) = file {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

const MAX_ARRAY_ITEMS: usize = 8;
const MAX_DEPTH: usize = 4;

/// Makes script-controlled arguments safe to log: object keys and strings are redacted,
/// arrays keep their first 8 items (the object holding them gets `<key>_count` with the real
/// length), and nesting stops after a few levels.
pub(crate) fn sanitize_args(value: &Value, redactor: &Redactor) -> Value {
    sanitize(value, redactor, 0)
}

fn sanitize(value: &Value, redactor: &Redactor, depth: usize) -> Value {
    match value {
        Value::String(s) => Value::String(redactor.redact_str(s).into_owned()),
        Value::Array(_) | Value::Object(_) if depth >= MAX_DEPTH => Value::Null,
        Value::Array(items) => Value::Array(
            items.iter().take(MAX_ARRAY_ITEMS).map(|v| sanitize(v, redactor, depth + 1)).collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, v) in map {
                let key = redactor.redact_str(key).into_owned();
                if let Value::Array(items) = v {
                    if items.len() > MAX_ARRAY_ITEMS {
                        out.insert(format!("{key}_count"), items.len().into());
                    }
                }
                out.insert(key, sanitize(v, redactor, depth + 1));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Current time as RFC 3339 UTC with millisecond precision.
pub fn now_rfc3339() -> String {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    format_rfc3339(since_epoch.as_secs(), since_epoch.subsec_millis())
}

fn format_rfc3339(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (H. Hinnant), valid for the whole proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn formats_known_instants() {
        assert_eq!(format_rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_rfc3339(1_709_210_096, 42), "2024-02-29T12:34:56.042Z");
    }

    #[test]
    fn creates_file_lazily_and_appends_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path());
        assert!(!log.path().exists());
        for i in 0..2 {
            log.record(&AuditEntry {
                time: now_rfc3339(),
                function: "fs.read".into(),
                args: json!({"path": "a"}),
                outcome: Outcome::Ok,
                rule: None,
                duration_ms: i,
                result_bytes: 3,
            });
        }
        let text = fs::read_to_string(log.path()).unwrap();
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn unwritable_location_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".ader"), "a file, not a directory").unwrap();
        AuditLog::new(dir.path()).record(&AuditEntry {
            time: now_rfc3339(),
            function: "f".into(),
            args: json!({}),
            outcome: Outcome::Error,
            rule: None,
            duration_ms: 0,
            result_bytes: 0,
        });
    }

    fn entry(args: Value) -> AuditEntry {
        AuditEntry {
            time: now_rfc3339(),
            function: "fs.read".into(),
            args,
            outcome: Outcome::Ok,
            rule: None,
            duration_ms: 0,
            result_bytes: 0,
        }
    }

    #[test]
    fn oversized_entries_keep_function_and_outcome_but_drop_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path());
        log.record(&entry(json!({"path": "x".repeat(MAX_ENTRY_BYTES)})));
        let text = fs::read_to_string(log.path()).unwrap();
        assert!(text.len() <= MAX_ENTRY_BYTES, "{}", text.len());
        let line: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!((line["function"].as_str(), line["outcome"].as_str()), (Some("fs.read"), Some("ok")));
        assert!(line["args"]["omitted"].is_string());
    }

    #[test]
    fn a_symlinked_log_is_not_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("victim.txt");
        fs::write(&target, "keep\n").unwrap();
        fs::create_dir(dir.path().join(".ader")).unwrap();
        symlink(&target, dir.path().join(".ader/audit.jsonl")).unwrap();
        AuditLog::new(dir.path()).record(&entry(json!({})));
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");
    }

    #[test]
    fn sanitize_redacts_keys_caps_arrays_and_depth() {
        let r = Redactor::new(["topsecret-value".to_string()]);
        let v = json!({
            "topsecret-value": "topsecret-value in text",
            "list": (0..20).collect::<Vec<_>>(),
            "deep": {"a": {"b": {"c": {"d": {"e": 1}}}}},
        });
        let out = sanitize_args(&v, &r);
        assert_eq!(out["[redacted]"], "[redacted] in text");
        assert_eq!(out["list"], json!([0, 1, 2, 3, 4, 5, 6, 7]));
        assert_eq!(out["list_count"], 20);
        assert_eq!(out["deep"]["a"]["b"]["c"], Value::Null);
    }
}
