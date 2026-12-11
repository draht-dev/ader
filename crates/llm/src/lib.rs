//! Model providers. Currently Anthropic Messages over blocking HTTP with SSE streaming.
//!
//! The model sees exactly one tool, so [`Request`] holds a single [`Tool`] by construction.
//! Assistant content blocks are kept as raw JSON so they can be replayed unchanged
//! (thinking blocks are signed and must not be edited).

mod anthropic;
mod error;
mod sse;

use std::sync::atomic::AtomicBool;

use serde_json::Value;

pub use anthropic::{Anthropic, Auth};
pub use error::LlmError;

/// A system prompt block; `cache` puts a 5-minute ephemeral cache breakpoint on it.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemBlock {
    pub text: String,
    pub cache: bool,
}

/// The single tool offered to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// One conversation turn element. Consecutive user-side items are sent as one user message.
/// The API allows at most 4 cache breakpoints per request (system + messages together).
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    User {
        text: String,
        cache: bool,
    },
    /// Content blocks exactly as returned in [`Response::blocks`].
    Assistant {
        blocks: Vec<Value>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
        cache: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// Bare model id such as `claude-haiku-5-5`.
    pub model: String,
    pub system: Vec<SystemBlock>,
    pub tool: Tool,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    /// Sent as `output_config.effort` when set; otherwise the model default applies.
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    /// A safety refusal. Not an error; `Response::tool_uses` is empty for it because a
    /// refusal can cut a tool call off mid-input.
    Refusal,
    PauseTurn,
    Other(String),
}

/// Token counts. `input` excludes cache reads and writes, as in the API.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub id: String,
    pub model: String,
    /// Raw content blocks, to be replayed unchanged in [`Message::Assistant`].
    pub blocks: Vec<Value>,
    /// Concatenated `text` blocks.
    pub text: String,
    pub tool_uses: Vec<ToolUse>,
    pub stop_reason: StopReason,
    pub usage: Usage,
}

/// Incremental output, delivered while the response streams in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StreamEvent<'a> {
    TextDelta(&'a str),
    ToolUseStart {
        name: &'a str,
    },
    /// Raw partial JSON of the tool input; not parseable on its own.
    ToolInputDelta(&'a str),
}

pub trait Provider: Send + Sync {
    /// Send one request and block until the response is complete. `cancel` is polled
    /// between stream events and yields [`LlmError::Cancelled`].
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError>;
}

/// (input, output, cache read) in USD per million tokens.
fn prices(model: &str) -> Option<(f64, f64, Option<f64>)> {
    match model {
        "claude-haiku-5-5" => Some((0.10, 0.50, None)),
        "claude-sonnet-5-5" => Some((2.00, 10.00, Some(0.10))),
        "claude-opus-5-5" => Some((4.00, 20.00, Some(0.20))),
        _ => None,
    }
}

/// Cost of one response in USD, or `None` for an unknown model. Cache writes are priced
/// at the 5-minute rate (1.25x input); cache reads at 0.1x input unless a price is listed.
pub fn cost_usd(model: &str, usage: &Usage) -> Option<f64> {
    let (input, output, read) = prices(model)?;
    let read = read.unwrap_or(input * 0.1);
    let total = usage.input as f64 * input
        + usage.output as f64 * output
        + usage.cache_read as f64 * read
        + usage.cache_write as f64 * input * 1.25;
    Some(total / 1_000_000.0)
}
