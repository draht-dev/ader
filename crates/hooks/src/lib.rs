//! Hook pipeline and budgets around host functions. See draht-dev/ader#5.

use serde::Serialize;

/// Why a host call was refused. Reaches the script as a thrown error with exactly these fields.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Violation {
    pub kind: ViolationKind,
    /// The rule that fired, e.g. `"budget.max_file_kb"` or `"allow.write"`.
    pub rule: String,
    pub limit: Option<u64>,
    pub used: Option<u64>,
    pub message: String,
    /// What the script can do instead, e.g. how to read a large file in parts.
    pub hint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ViolationKind {
    Budget,
    Policy,
    Deny,
}
