//! The agent loop of ader: prompt prefix, one-tool conversation with a model, token budget
//! and the session log. Providers and script engines are injected, so tests run without a
//! network.

mod agent;
mod cost_log;
mod prompt;
mod route;
mod session;
mod task_budget;

pub use agent::{Agent, Event, Exit, Report, Task};
pub use prompt::{tool_description, Prefix, CODEMODE, HINT, SYSTEM, TOOL_NAME};
pub use route::{Fallback, ModelTurns, Skipped};
