//! One JSONL file per run under `.ader/sessions/`. Writing is best effort: a broken log
//! must never fail the task.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ader_hooks::{now_rfc3339, Redactor};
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
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}-{}.jsonl", timestamp(), random_hex()));
        let file = OpenOptions::new().write(true).create_new(true).open(&path)?;
        Ok(Self { file: Some(file), path: Some(path), redactor })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Appends one line with every string redacted. After the first failure the log is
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
