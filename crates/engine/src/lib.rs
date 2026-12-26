//! Script boundary. A script has no capability except the host functions it is given.
//!
//! This crate knows nothing about files, processes, policies or budgets: it runs source code
//! against a [`Host`] and reports an outcome. The script language is an implementation detail
//! of the backend, so a second backend (for example Python via Monty) fits behind [`Engine`].

use std::collections::BTreeMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

mod bound;
mod names;
mod output;
mod quickjs;
mod source;

pub use quickjs::QuickJs;

/// A sensible [`Limits::concurrent_calls`].
pub const DEFAULT_CONCURRENT_CALLS: usize = 4;
/// A sensible [`Limits::max_reply_bytes`].
pub const DEFAULT_MAX_REPLY_BYTES: usize = 32 << 20;
/// A sensible [`Limits::max_pending_reply_bytes`].
pub const DEFAULT_MAX_PENDING_REPLY_BYTES: usize = 64 << 20;

/// What scripts can reach. Implemented by the tool host (`ader-tools`).
pub trait Host: Send + Sync {
    /// Dotted names of the callable functions, e.g. `"fs.read"`, exposed as `tools.fs.read`.
    fn functions(&self) -> Vec<String>;

    /// Runs one host function. `args` is the single argument object the script passed.
    /// A call that can block (a child process, a slow file) must return by `ctx.deadline` and
    /// should return early once the context says so ([`CallContext::is_cancelled`]): the engine cannot interrupt a host call.
    /// Calls of one script may run on several threads at once, so `call` must be re-entrant.
    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError>;

    /// Takes the number of the next call, in the order the script makes its calls: the engine asks
    /// once per call, before the call goes to a worker, and hands the number to [`Host::call`] in
    /// [`CallContext::seq`]. Numbers never repeat; a call that is refused or skipped before it reaches
    /// the host still has used its number, so there can be gaps. `None`: the host does not number.
    fn call_number(&self) -> Option<u64> {
        None
    }

    /// A call the script made was refused by the engine before it reached the host (too many calls
    /// waiting). Report it as a refused call with the number taken for it; the script has already
    /// got the error. Called in the order of the calls, with their numbers. Default: nothing.
    ///
    /// Reports are made on a thread of their own, so a slow callback never delays the cancel flag or
    /// the deadline reaching the script. They wait in a queue of 256: a script that goes on calling
    /// while the host is slow here waits for room. If the deadline or the cancel flag ends that
    /// wait, the call that was waiting is treated like one made after the script was stopped: the
    /// script gets the stop error, and the call is not numbered or reported. Every call that was
    /// queued is reported before `run` returns. A name the host does not know goes to
    /// [`Host::call_refused_unknown`], shortened to 256 bytes.
    ///
    /// Like [`Host::call`], the callback is cooperative: `ctx` carries the deadline, the cancel
    /// flag and the stop flag, and a callback that waits for anything must return promptly once
    /// `ctx.is_cancelled()` or the deadline says the run is over. `run` returns when every
    /// callback has returned; a callback that never does keeps `run` from returning, and reports
    /// are never dropped to avoid that.
    fn call_refused(&self, _function: &str, _seq: Option<u64>, _reason: &str, _ctx: &CallContext<'_>) {}

    /// Like [`Host::call_refused`] for a call to a name the host does not have: `display` is the
    /// start of that name (at most 256 bytes) and may spell a function the host does have, which
    /// this call was not. Default: nothing.
    /// The same contract for `ctx` applies.
    fn call_refused_unknown(&self, _display: &str, _seq: Option<u64>, _reason: &str, _ctx: &CallContext<'_>) {
    }
}

/// What a host call may use up: the time left for the script, and the user's cancel flag.
pub struct CallContext<'a> {
    /// When the running script is stopped.
    pub deadline: Instant,
    /// The caller's own cancel flag: set the moment the user cancels the task, with no relay in
    /// between.
    pub cancel: &'a AtomicBool,
    /// Set by the engine when the script ended and no longer needs the call.
    pub stop: Option<&'a AtomicBool>,
    /// The call's number from [`Host::call_number`]; `None` for a caller that is not an engine.
    pub seq: Option<u64>,
}

impl<'a> CallContext<'a> {
    /// A context without an engine-side stop flag.
    pub fn new(deadline: Instant, cancel: &'a AtomicBool) -> Self {
        Self { deadline, cancel, stop: None, seq: None }
    }

    /// Whether the task was cancelled or the script no longer needs this call.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || self.stop.is_some_and(|s| s.load(Ordering::SeqCst))
    }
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
        f.write_str("SpillMask")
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
    /// The same directory as a descriptor, when the caller holds one. Spill files are then made
    /// relative to it and never by the name in `spill_dir`, which something else may have
    /// replaced since the caller made the directory; `spill_dir` only names them in the result.
    pub spill_dir_fd: Option<Arc<OwnedFd>>,
    /// The most this run may write to its spill file, output and error text together. At the
    /// limit the file is closed where it is. `0` writes no spill file.
    pub spill_bytes: u64,
    /// Masks the spill file as it is written, so that a secret in the output is never on disk.
    /// `None` writes the text as it is.
    pub spill_mask: Option<SpillMaskFactory>,
    /// Host calls of one script that may run at the same time (at least 1). Calls past the cap
    /// wait for a free slot.
    pub concurrent_calls: usize,
    /// The most one host reply may hold, as serialized JSON. A larger reply reaches the script as
    /// an error, so a single call cannot push a huge value into the runtime. Values below 256
    /// are treated as 256, so that the error replacing an oversized reply always fits.
    pub max_reply_bytes: usize,
    /// A soft limit on replies that finished but that the script has not taken yet: a worker
    /// starts no new host call while they hold this much or more. Workers that had already
    /// passed that check still add their replies, so the exact worst case is
    /// `max_pending_reply_bytes - 1 + concurrent_calls * max_reply_bytes`. Together with
    /// `memory_bytes` this bounds what a script can make the process hold through parallel calls.
    /// `0` is treated as `1`: one reply at a time.
    pub max_pending_reply_bytes: usize,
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
