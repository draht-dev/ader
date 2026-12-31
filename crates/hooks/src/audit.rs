//! Append-only audit log of host calls: `<project>/.ader/audit.jsonl`.

use std::borrow::Cow;
use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{openat, Mode, OFlags, CWD};
use serde::Serialize;
use serde_json::{json, Map, Number, Value};

use crate::redact::{Redactor, MARKER};
use crate::state_log::LogFile;

/// One line of the audit log.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    /// RFC 3339, UTC.
    pub time: String,
    /// Invocation number of the call within the run, from 1: the order the calls were dispatched in.
    /// Lines appear in completion order, so under parallel calls `seq` is not increasing.
    pub seq: u64,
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

/// An [`AuditEntry`] as written: same fields in the same order, redacted.
#[derive(Serialize)]
struct Line<'a> {
    time: Cow<'a, str>,
    seq: Value,
    function: Cow<'a, str>,
    args: &'a Value,
    outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<Cow<'a, str>>,
    duration_ms: Value,
    result_bytes: Value,
}

impl<'a> Line<'a> {
    fn new(entry: &'a AuditEntry, redactor: &Redactor) -> Self {
        let number = |n: u64| {
            let n = Number::from(n);
            if redactor.number_has_secret(&n) {
                Value::String(MARKER.to_owned())
            } else {
                Value::Number(n)
            }
        };
        Self {
            time: redactor.redact_str(&entry.time),
            // A counter, not data: it stays a number so events and audit lines can be matched by it.
            seq: Value::Number(Number::from(entry.seq)),
            function: redactor.redact_str(&entry.function),
            args: &entry.args,
            outcome: entry.outcome,
            rule: entry.rule.as_deref().map(|r| redactor.redact_str(r)),
            duration_ms: number(entry.duration_ms),
            result_bytes: number(entry.result_bytes),
        }
    }
}

/// The entry as the log writes it: redacted, and without arguments when the line would be too
/// large. `None` when it cannot be serialized.
pub(crate) fn recorded(entry: &AuditEntry, redactor: &Redactor) -> Option<Value> {
    let line = serde_json::to_string(&Line::new(entry, redactor)).ok()?;
    if line.len() > MAX_ENTRY_BYTES {
        let mut slim = entry.clone();
        slim.args = json!({"omitted": "arguments too large to log"});
        return serde_json::to_value(Line::new(&slim, redactor)).ok();
    }
    serde_json::to_value(Line::new(entry, redactor)).ok()
}

/// Writes [`AuditEntry`] lines. The file and its directory are created on the first write.
#[derive(Debug)]
pub struct AuditLog {
    /// The project root, opened when the log was made: lines go to the project the task began in,
    /// whatever has taken the path's place since. A root that cannot be opened gets no log for the
    /// run (see [`AuditLog::disabled`]): by path, a line could land in a project that replaced it.
    root_fd: Option<OwnedFd>,
    /// Where the root is, looked at once: what is opened under it must be there too.
    root_place: Option<crate::teardown::Place>,
    file: LogFile,
    path: PathBuf,
    limit: u64,
    state: Mutex<LogState>,
}

#[derive(Debug, Default)]
struct LogState {
    /// Bytes this run has appended.
    written: u64,
    /// The limit was reached and the closing line is out: nothing more is written.
    full: bool,
    /// Why logging was switched off for the rest of the run.
    disabled: Option<String>,
}

/// One entry is at most this many bytes of JSON; larger ones are logged without arguments.
pub const MAX_ENTRY_BYTES: usize = 4096;

/// At most this many bytes are appended per run, so a script that makes millions of calls
/// cannot fill the disk through the log.
pub const MAX_LOG_BYTES: u64 = 8 << 20;

/// Room kept for the closing `log_full` line.
const FULL_LINE_RESERVE: u64 = 256;

impl AuditLog {
    pub fn new(project_root: &std::path::Path) -> Self {
        Self::with_limit(project_root, MAX_LOG_BYTES)
    }

    /// Like [`AuditLog::new`] with another per-run limit; for tests and unusual setups.
    pub fn with_limit(project_root: &std::path::Path, limit_bytes: u64) -> Self {
        let root_fd =
            openat(CWD, project_root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty());
        let disabled = root_fd.as_ref().err().map(|e| {
            format!(
                "cannot open the project root {}, so there is no way to write the log safely ({e})",
                project_root.display()
            )
        });
        let root_place = root_fd.as_ref().ok().and_then(crate::teardown::place_of);
        let disabled = disabled.or_else(|| {
            root_place.is_none().then(|| {
                format!(
                    "cannot look at the project root {}, so there is no way to write the log safely",
                    project_root.display()
                )
            })
        });
        Self {
            root_place,
            root_fd: root_fd.ok(),
            file: LogFile::new("audit.jsonl"),
            path: project_root.join(".ader").join("audit.jsonl"),
            limit: limit_bytes,
            state: Mutex::new(LogState { disabled, ..LogState::default() }),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Why logging is off for this run, for example a FIFO or a second hard link.
    pub fn disabled(&self) -> Option<String> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).disabled.clone()
    }

    pub(crate) fn take_permissions_warning(&self) -> Option<String> {
        self.file.take_permissions_warning()
    }

    /// Appends one line. Failures are ignored: a broken log must not fail the host call.
    /// Nothing is written to an unsafe target or past the size limit.
    pub fn record(&self, entry: &AuditEntry) {
        self.record_with(entry, &Redactor::default());
    }

    /// [`AuditLog::record`] with every field of the finished line checked against `redactor`'s
    /// secrets: the strings and the numbers the host generated (`duration_ms`, `result_bytes`)
    /// too, as the last step before the line is written.
    /// True when the line reached the log; false when the log is full, off or unusable.
    pub fn record_with(&self, entry: &AuditEntry, redactor: &Redactor) -> bool {
        let Ok(mut line) = serde_json::to_string(&Line::new(entry, redactor)) else { return false };
        if line.len() > MAX_ENTRY_BYTES {
            let mut slim = entry.clone();
            slim.args = json!({"omitted": "arguments too large to log"});
            let Ok(slim_line) = serde_json::to_string(&Line::new(&slim, redactor)) else { return false };
            line = slim_line;
        }
        line.push('\n');
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.full || state.disabled.is_some() {
            return false;
        }
        let mut file = match self.open_log() {
            Ok(file) => file,
            Err((e, unsafe_target)) => {
                // Other failures (a missing directory, permissions) may be fixed: retry next call.
                if unsafe_target {
                    state.disabled = Some(e.to_string());
                }
                return false;
            }
        };
        if state.written + line.len() as u64 + FULL_LINE_RESERVE > self.limit {
            let closing = json!({
                "event": "log_full",
                "time": now_rfc3339(),
                "limit_bytes": self.limit,
            });
            let _ = file.write_all(format!("{closing}\n").as_bytes());
            state.full = true;
            return false;
        }
        if file.write_all(line.as_bytes()).is_ok() {
            state.written += line.len() as u64;
            return true;
        }
        false
    }
}

impl AuditLog {
    /// Opens the log for appending, making `.ader` and the file if need be. The error says whether
    /// the log should stay off for the rest of the run.
    fn open_log(&self) -> Result<File, (std::io::Error, bool)> {
        let plain = |e| (e, false);
        // Never missing while logging is on: without the root the log starts switched off.
        let Some(root) = &self.root_fd else {
            return Err(plain(std::io::Error::other("the project root is not open")));
        };
        let Some(home) = self.root_place else {
            return Err(plain(std::io::Error::other("the project root's place is not known")));
        };
        let ader = crate::state::ensure_state_dir_in(root, home).map_err(plain)?;
        self.file.open_in(&ader, home)
    }

    /// Appends `entry` for the task's cleanup, which runs after the project may have been renamed
    /// and something else put in its place: the log is opened relative to `root`, the project
    /// root descriptor the task held, and nothing is created by path (no `.ader`, no
    /// `.gitignore`). False when the line did not reach the log, for any reason, including one
    /// that is too large for an entry: the caller then reports it elsewhere.
    pub(crate) fn record_at(&self, entry: &AuditEntry, redactor: &Redactor, root: &OwnedFd) -> bool {
        let Ok(mut line) = serde_json::to_string(&Line::new(entry, redactor)) else { return false };
        if line.len() > MAX_ENTRY_BYTES {
            return false;
        }
        line.push('\n');
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.full
            || state.disabled.is_some()
            || state.written + line.len() as u64 + FULL_LINE_RESERVE > self.limit
        {
            return false;
        }
        let dir = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let Ok(ader) = openat(root, ".ader", dir, Mode::empty()) else { return false };
        // On the project's own device and mount, like everything teardown touches.
        let Some(home) = crate::teardown::place_of(root) else { return false };
        if crate::teardown::place_of(&ader) != Some(home) {
            return false;
        }
        let mut file = match self.file.open_in(&ader, home) {
            Ok(file) => file,
            Err((e, unsafe_target)) => {
                if unsafe_target {
                    state.disabled = Some(e.to_string());
                    let warning = format!("the audit log is off for this run: {e}");
                    let _ = writeln!(std::io::stderr(), "ader: warning: {}", redactor.redact_str(&warning));
                }
                return false;
            }
        };
        // Cleanup runs in Drop, after the last opportunity to send an event.
        if let Some(warning) = self.take_permissions_warning() {
            let _ = writeln!(std::io::stderr(), "ader: warning: {}", redactor.redact_str(&warning));
        }
        if file.write_all(line.as_bytes()).is_err() {
            return false;
        }
        state.written += line.len() as u64;
        true
    }
}

const MAX_ARRAY_ITEMS: usize = 8;
const MAX_DEPTH: usize = 4;

/// Makes script-controlled arguments safe to log: object keys, strings and numbers are redacted,
/// arrays keep their first 8 items (the object holding them gets `<key>_count` with the real
/// length), and nesting stops after a few levels.
pub(crate) fn sanitize_args(value: &Value, redactor: &Redactor) -> Value {
    let mut out = sanitize(value, redactor, 0);
    // A last pass over what is written, generated fields (`<key>_count`) and numbers included.
    redactor.redact_value(&mut out);
    out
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

/// Seconds since 1970 of a time as [`now_rfc3339`] writes it. The milliseconds are dropped.
pub fn parse_rfc3339(time: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| time.get(range)?.parse::<u64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !time.ends_with('Z') || year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days-from-civil, the inverse of `format_rfc3339`.
    let year = year - u64::from(month <= 2);
    let (era, yoe) = (year / 400, year % 400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = (era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy).checked_sub(719_468)?;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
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
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};

    use rustix::fs::OFlags;

    use super::*;

    /// rustix has no `mknodat` on macOS; the `mkfifo` program exists on every Unix we support.
    fn make_fifo(path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
        let status = std::process::Command::new("mkfifo").arg("-m").arg("600").arg(path.as_ref()).status()?;
        status.success().then_some(()).ok_or_else(|| std::io::Error::other("mkfifo failed"))
    }

    #[test]
    fn formats_known_instants() {
        assert_eq!(format_rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_rfc3339(1_709_210_096, 42), "2024-02-29T12:34:56.042Z");
        for secs in [0, 951_782_399, 951_782_400, 1_709_210_096, 1_798_761_599, 1_798_761_600, 4_107_542_400]
        {
            assert_eq!(parse_rfc3339(&format_rfc3339(secs, 7)), Some(secs));
        }
        for bad in
            ["", "now", "2026-13-01T00:00:00.000Z", "2026-12-01T00:00:00.000+01:00", "2026-12-é1T00:00:00Z"]
        {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
    }

    #[test]
    fn creates_file_lazily_and_appends_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path());
        assert!(!log.path().exists());
        for i in 0..2 {
            log.record(&AuditEntry {
                time: now_rfc3339(),
                seq: 1,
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
            seq: 1,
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
            seq: 1,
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
    fn a_root_that_cannot_be_opened_gets_no_log_even_if_another_project_takes_its_place() {
        let scratch = tempfile::tempdir().unwrap();
        if crate::teardown_tests::skip_without_permissions(scratch.path()) {
            return;
        }
        let root = scratch.path().join("project");
        fs::create_dir(&root).unwrap();
        // Search without read: the path is walkable, the directory cannot be opened for reading.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o300)).unwrap();
        let log = AuditLog::new(&root);
        let moved = scratch.path().join("moved");
        fs::rename(&root, &moved).unwrap();
        fs::create_dir_all(root.join(".ader")).unwrap();
        log.record(&entry(json!({})));
        log.record(&entry(json!({})));
        fs::set_permissions(&moved, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!root.join(".ader/audit.jsonl").exists(), "a line went into the replacement project");
        assert!(!moved.join(".ader/audit.jsonl").exists());
        let reason = log.disabled().unwrap_or_default();
        assert!(reason.contains("cannot open the project root"), "{reason:?}");
        assert!(!reason.contains("off for this run"), "the caller says that: {reason:?}");
    }

    /// Runs `f` on a thread and fails the test, instead of hanging it, when `f` takes too long.
    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10)).expect("timed out: the call blocked")
    }

    fn mkfifo(path: &std::path::Path) {
        make_fifo(path).unwrap();
    }

    #[test]
    fn a_fifo_in_place_of_the_log_disables_logging_without_blocking() {
        // Without a reader an O_WRONLY open fails with ENXIO; with one it succeeds on a FIFO.
        for with_reader in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join(".ader")).unwrap();
            let fifo = dir.path().join(".ader/audit.jsonl");
            mkfifo(&fifo);
            let _reader = with_reader.then(|| {
                OpenOptions::new()
                    .read(true)
                    .custom_flags(OFlags::NONBLOCK.bits() as i32)
                    .open(&fifo)
                    .unwrap()
            });
            let root = dir.path().to_path_buf();
            let reason = within(move || {
                let log = AuditLog::new(&root);
                log.record(&entry(json!({})));
                log.record(&entry(json!({})));
                log.disabled()
            });
            let reason = reason.unwrap_or_default();
            assert!(reason.contains("not a regular file"), "reader={with_reader}: {reason:?}");
        }
    }

    #[test]
    fn log_and_state_directory_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path());
        log.record(&entry(json!({})));
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(log.path()), 0o600);
        assert_eq!(mode(&dir.path().join(".ader")), 0o700);
    }

    #[test]
    fn the_log_stops_at_its_limit_with_one_final_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::with_limit(dir.path(), 900);
        for _ in 0..20 {
            log.record(&entry(json!({"path": "a"})));
        }
        let text = fs::read_to_string(log.path()).unwrap();
        assert!(text.len() <= 900, "{}", text.len());
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let last = lines.last().unwrap();
        assert_eq!(last["event"], "log_full", "{last}");
        assert_eq!(lines.iter().filter(|l| l["event"] == "log_full").count(), 1);
        assert!(lines.len() >= 3, "some entries fit before the limit");
        // Nothing more for this run, however many calls follow.
        let size = text.len();
        log.record(&entry(json!({})));
        assert_eq!(fs::metadata(log.path()).unwrap().len() as usize, size);
        // A new run (a new AuditLog) counts from zero again.
        let fresh = AuditLog::with_limit(dir.path(), 900);
        fresh.record(&entry(json!({})));
        assert!(fs::metadata(log.path()).unwrap().len() as usize > size);
    }

    #[test]
    fn sanitize_redacts_keys_caps_arrays_and_depth() {
        let r = Redactor::new(["topsecret-value-0123456789".to_string()]);
        let v = json!({
            "topsecret-value-0123456789": "topsecret-value-0123456789 in text",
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

#[cfg(test)]
mod number_tests {
    use super::*;

    #[test]
    fn numbers_that_spell_a_secret_are_not_logged() {
        let redactor = Redactor::new(["7733114477331144".to_owned()]);
        let args = json!({"path": "not-a-file", "offset": 7_733_114_477_331_144_u64, "list": (0..20).collect::<Vec<_>>()});
        let line = sanitize_args(&args, &redactor).to_string();
        assert!(!line.contains("7733114477331144"), "{line}");
        assert!(line.contains(r#""offset":"[redacted]""#), "{line}");
    }
}
