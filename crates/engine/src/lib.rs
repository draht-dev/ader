//! Script boundary. A script has no capability except the host functions it is given.
//!
//! This crate knows nothing about files, processes, policies or budgets: it runs source code
//! against a [`Host`] and reports an outcome. The script language is an implementation detail
//! of the backend, so a second backend (for example Python via Monty) fits behind [`Engine`].

use serde_json::{Map, Value};

/// What scripts can reach. Implemented by the tool host (`ader-tools`).
pub trait Host: Send + Sync {
    /// Dotted names of the callable functions, e.g. `"fs.read"`, exposed as `tools.fs.read`.
    fn functions(&self) -> Vec<String>;

    /// Runs one host function. `args` is the single argument object the script passed.
    fn call(&self, function: &str, args: Value) -> Result<Value, HostError>;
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
