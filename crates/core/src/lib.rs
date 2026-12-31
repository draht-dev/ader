//! The agent loop of ader: prompt prefix, one-tool conversation with a model, token budget
//! and the session log. Providers and script engines are injected, so tests run without a
//! network.

mod agent;
mod cache;
mod cache_report;
mod conversation;
mod cost_log;
mod frontmatter;
mod project;
mod prompt;
mod route;
mod session;
mod skills;
mod task_budget;

pub use agent::{Agent, Event, Exit, Report, Task};
pub use cache::CacheMiss;
pub use cache_report::{CacheReport, CacheTotals, Misses};
pub use conversation::Conversation;
pub use project::{ProjectContext, MAX_INSTRUCTIONS_BYTES};
pub use prompt::{tool_description, Prefix, CODEMODE, CODE_GRAPH, HINT, SYSTEM, TOOL_NAME};
pub use route::{Fallback, ModelTurns, Skipped};
pub use skills::Skill;
