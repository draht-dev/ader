//! Script boundary. A script has no capability except the host functions it is given.
//!
//! This crate knows nothing about files, processes, policies or budgets: it runs source code
//! against a [`Host`] and reports an outcome. The script language is an implementation detail
//! of the backend, so a second backend (for example Python via Monty) fits behind [`Engine`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

mod bound;
mod output;
mod quickjs;
mod source;

pub use quickjs::QuickJs;

/// What scripts can reach. Implemented by the tool host (`ader-tools`).
pub trait Host: Send + Sync {
    /// Dotted names of the callable functions, e.g. `"fs.read"`, exposed as `tools.fs.read`.
    fn functions(&self) -> Vec<String>;

    /// Runs one host function. `args` is the single argument object the script passed.
    /// A call that can block (a child process, a slow file) must return by `ctx.deadline` and
    /// should return early once `ctx.cancel` is set: the engine cannot interrupt a host call.
    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError>;
}

/// What a host call may use up: the time left for the script, and the user's cancel flag.
pub struct CallContext<'a> {
    /// When the running script is stopped.
    pub deadline: Instant,
    /// Set when the user cancels the task.
    pub cancel: &'a AtomicBool,
}

/// A failed host call. Thrown inside the script as an error with this `name` and `message`
/// and with every entry of `fields` copied onto the error object, so a script can `catch`
/// it and branch on, say, `e.rule`.
#[derive(Debug, Clone, PartialEq)]
pub struct HostError {
    /// Error name seen by the script, e.g. `"Violation"` or `"Error"`.
    pub name: String,
    pub message: String,
    pub fields: Map<String, Value>,
}

impl HostError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { name: "Error".into(), message: message.into(), fields: Map::new() }
    }
}

/// Masks what is written to a spill file, piece by piece: a secret can straddle two pieces, so
/// an implementation holds back what might still turn into one. One instance per run.
pub trait SpillMask {
    /// The part of the text so far that is final, masked.
    fn push(&mut self, text: &str) -> String;
    /// What is still held back, masked; the run is over.
    fn finish(&mut self) -> String;
}

/// Makes the [`SpillMask`] of one run.
#[derive(Clone)]
pub struct SpillMaskFactory(std::sync::Arc<dyn Fn() -> Box<dyn SpillMask> + Send + Sync>);

impl SpillMaskFactory {
    pub fn new(make: impl Fn() -> Box<dyn SpillMask> + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(make))
    }

    pub(crate) fn make(&self) -> Box<dyn SpillMask> {
        (self.0)()
    }
}

impl std::fmt::Debug for SpillMaskFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SpillMaskFactory")
    }
}

/// Resource limits for one script run.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Memory the script runtime may use.
    pub memory_bytes: usize,
    /// Wall-clock deadline for the whole script, host calls included.
    pub time: Duration,
    /// Bytes of output returned to the model; the rest goes to a file in `spill_dir`.
    pub output_bytes: usize,
    /// Where the complete output of a truncated run is written (created if missing, files are
    /// private to the user). The caller owns cleanup.
    pub spill_dir: PathBuf,
    /// The most this run may write to its spill file, output and error text together. At the
    /// limit the file is closed where it is. `0` writes no spill file.
    pub spill_bytes: u64,
    /// Masks the spill file as it is written, so that a secret in the output is never on disk.
    /// `None` writes the text as it is.
    pub spill_mask: Option<SpillMaskFactory>,
}

/// JSON values kept between scripts (`store` / `load` in the script).
pub type Store = BTreeMap<String, Value>;

/// Output beyond the cap: what was cut and where the complete output is.
#[derive(Debug, Clone, PartialEq)]
pub struct Truncation {
    pub omitted_bytes: u64,
    /// The file with the complete output; `None` when it could not be kept.
    pub full_output: Option<PathBuf>,
    /// `full_output` holds everything that was cut; `false` when it stops at `spill_bytes` (or
    /// when there is no file).
    pub full_output_complete: bool,
    /// Bytes this run wrote to `full_output`, as counted by the engine, not read from the file.
    pub written_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The source text or its options line is invalid.
    Source,
    /// The script does not parse.
    Syntax,
    /// The script threw, or the backend failed.
    Thrown,
    Timeout,
    Memory,
    /// The caller set the cancel flag.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScriptError {
    pub kind: ErrorKind,
    pub name: String,
    pub message: String,
    /// Line in the script as written, when known.
    pub line: Option<u32>,
    /// Extra data carried by the error, e.g. from a [`HostError`].
    pub fields: Map<String, Value>,
}

/// The result of one script run.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    pub duration: Duration,
    /// Output cut to the cap at a UTF-8 boundary.
    pub output: String,
    pub truncated: Option<Truncation>,
    pub error: Option<ScriptError>,
}

/// A script backend. A run reports every failure in the [`Outcome`] and does not panic.
pub trait Engine: Send + Sync {
    fn name(&self) -> &'static str;

    /// Runs `source` against `host`. `store` is replaced only when the script completes.
    /// Setting `cancel` stops the script like a passed deadline.
    fn run(
        &self,
        source: &str,
        host: Arc<dyn Host>,
        limits: &Limits,
        store: &mut Store,
        cancel: &AtomicBool,
    ) -> Outcome;
}

/// The text the model gets back for `outcome`.
pub fn render(outcome: &Outcome) -> String {
    let verdict = if outcome.ok { "completed" } else { "failed" };
    let mut text = format!("Script {verdict} in {:.1}s", outcome.duration.as_secs_f64());
    if !outcome.output.is_empty() {
        text.push('\n');
        text.push_str(&outcome.output);
    }
    if let Some(error) = &outcome.error {
        text.push_str(&format!("\n{}: {}", error.name, error.message));
        if let Some(line) = error.line {
            text.push_str(&format!(" (line {line})"));
        }
        if !error.fields.is_empty() {
            text.push('\n');
            text.push_str(&Value::Object(error.fields.clone()).to_string());
        }
    }
    if let Some(cut) = &outcome.truncated {
        match &cut.full_output {
            Some(path) if !cut.full_output_complete => text.push_str(&format!(
                "\nOutput truncated: {} bytes omitted. First {} bytes kept in {}",
                cut.omitted_bytes,
                cut.written_bytes,
                path.display()
            )),
            Some(path) => text.push_str(&format!(
                "\nOutput truncated: {} bytes omitted. Full output: {}",
                cut.omitted_bytes,
                path.display()
            )),
            None => text.push_str(&format!(
                "\nOutput truncated: {} bytes omitted. The full output could not be kept.",
                cut.omitted_bytes
            )),
        }
    }
    text
}
