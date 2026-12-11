//! `ader.toml`. Every key has a default, so ader runs without a file. See draht-dev/ader#1.

/// Effective configuration of one project.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub model: Model,
    pub allow: Allow,
    pub budget: Budget,
    pub hooks: Hooks,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    /// `provider/model-id`, e.g. `"anthropic/claude-haiku-5-5"`.
    pub use_: String,
    /// Provider effort level (`low` to `max`). `None` leaves the provider default.
    pub effort: Option<String>,
    /// Output cap per model response.
    pub max_tokens: u32,
}

/// Hard limits. Paths are relative to the project root; `"."` is the whole project.
#[derive(Debug, Clone, PartialEq)]
pub struct Allow {
    pub read: Vec<String>,
    pub write: Vec<String>,
    /// Program names `exec` may start. Empty: no program may run.
    pub exec: Vec<String>,
}

/// Budgets of one task (one `ader -p` run).
#[derive(Debug, Clone, PartialEq)]
pub struct Budget {
    /// Per read or write.
    pub max_file_kb: u64,
    /// Per script.
    pub script_s: u64,
    /// Input plus output tokens per task.
    pub tokens: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hooks {
    /// Write `.ader/audit.jsonl`.
    pub log: bool,
    /// Cap for a single host-function result before it is truncated to a temp file.
    pub truncate_kb: u64,
    /// Add the "how to use codemode well" points to the tool description (draht-dev/ader#3).
    /// Off for the with/without comparison in the M1 gate (draht-dev/ader#7).
    pub hint: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: Model { use_: "anthropic/claude-haiku-5-5".into(), effort: None, max_tokens: 32_000 },
            allow: Allow { read: vec![".".into()], write: vec![".".into()], exec: Vec::new() },
            budget: Budget { max_file_kb: 1024, script_s: 60, tokens: 200_000 },
            hooks: Hooks { log: true, truncate_kb: 256, hint: true },
        }
    }
}
