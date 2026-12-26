//! One JSONL file per run under `.ader/sessions/`. Writing is best effort: a broken log
//! must never fail the task.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ader_hooks::{now_rfc3339, Redactor};
use rustix::fs::OFlags;
use serde_json::Value;

pub struct Session {
    file: Option<File>,
    path: Option<PathBuf>,
    redactor: Redactor,
}

impl Session {
    pub fn disabled(redactor: Redactor) -> Self {
        Self { file: None, path: None, redactor }
    }

    /// `state_dir` is the result of `ader_hooks::state_dir`.
    pub fn create(state_dir: &Path, redactor: Redactor) -> io::Result<Self> {
        let dir = state_dir.join("sessions");
        // The log holds every file the model read: private to the user, whatever the umask.
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let path = dir.join(format!("{}.jsonl", run_id()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&path)?;
        Ok(Self { file: Some(file), path: Some(path), redactor })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Appends one line with every string, object key and number that holds a credential redacted (ader's own words are shorter than a credential or listed as protocol words, so they stay). After the first failure the log is
    /// dropped and later calls succeed silently, so the caller reports the problem once.
    pub fn write(&mut self, mut line: Value) -> io::Result<()> {
        let Some(file) = self.file.as_mut() else { return Ok(()) };
        self.redactor.redact_value(&mut line);
        let mut text = line.to_string();
        text.push('\n');
        let result = file.write_all(text.as_bytes());
        if result.is_err() {
            self.file = None;
        }
        result
    }
}

/// A name for a run: the time it began and a random part.
pub fn run_id() -> String {
    format!("{}-{}", timestamp(), random_hex())
}

/// UTC `yyyymmddThhmmssZ`.
fn timestamp() -> String {
    let rfc = now_rfc3339();
    let mut out: String = rfc.chars().take(19).filter(|c| c.is_ascii_digit() || *c == 'T').collect();
    out.push('Z');
    out
}

/// 8 hex digits from the OS, or from clock and pid if `/dev/urandom` is unavailable.
fn random_hex() -> String {
    let mut bytes = [0u8; 4];
    let from_os = File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_ok();
    let n = if from_os {
        u32::from_le_bytes(bytes)
    } else {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        nanos ^ std::process::id().rotate_left(16)
    };
    format!("{n:08x}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_credential_is_masked_as_a_key_and_as_a_value_and_ader_s_own_words_stay() {
        let dir = tempfile::tempdir().unwrap();
        let key = "sk-session-key-0123456789";
        let redactor = Redactor::with_credentials([], [key.to_owned()]);
        let mut session = Session::create(dir.path(), redactor).unwrap();
        session
            .write(json!({"type": "tool_result", "tool_use_id": "t1", "content": format!("see {key}"),
                          "input": {key: 1, "reasoning_details": []}, "n": 1}))
            .unwrap();
        let text = std::fs::read_to_string(session.path().unwrap()).unwrap();
        let line: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(
            line,
            json!({"type": "tool_result", "tool_use_id": "t1", "content": "see [redacted]",
                   "input": {"[redacted]": 1, "reasoning_details": []}, "n": 1})
        );
    }
}
