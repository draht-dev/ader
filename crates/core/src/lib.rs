//! The agent loop of ader: prompt prefix, one-tool conversation with a model, token budget
//! and the session log. Providers and script engines are injected, so tests run without a
//! network.

mod agent;
mod frontmatter;
mod project;
mod prompt;
mod session;
mod skills;

pub use agent::{Agent, Event, Exit, Report, Task};
pub use project::{ProjectContext, MAX_INSTRUCTIONS_BYTES};
pub use prompt::{tool_description, Prefix, CODEMODE, HINT, SYSTEM, TOOL_NAME};
pub use skills::Skill;
