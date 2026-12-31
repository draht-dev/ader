//! Model providers: Anthropic Messages and OpenAI-compatible Chat Completions, both over
//! blocking HTTP with SSE streaming.
//!
//! The model sees exactly one tool, so [`Request`] holds a single [`Tool`] by construction.
//! Assistant content blocks are kept as raw JSON so they can be replayed unchanged
//! (thinking blocks are signed and must not be edited).

mod anthropic;
mod assemble;
mod error;
mod http;
mod openai;
mod provider;
mod route;
mod sse;
mod strict;

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::Value;

pub use anthropic::{Anthropic, Auth};
pub use error::LlmError;
pub use http::http_agent;
pub use openai::{openai_cost_usd, OpenAi, OpenAiFlavor};
pub use provider::{configured as configured_providers, from_env as provider_from_env};
pub use route::{check_replay, Attempt, Chain, ChainModel, NotReplayable};
pub use sse::SseParser;

/// How long a provider keeps what a cache breakpoint marks, counted from the start of the last request that
/// wrote or read it. Only Anthropic takes one: it charges 1.25 times the input price for a five-minute write
/// and twice the input price for a one-hour write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CacheTtl {
    #[default]
    FiveMinutes,
    OneHour,
}

impl CacheTtl {
    /// `5m` or `1h`, as in the configuration and in Anthropic's `cache_control.ttl`.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "5m" => Some(Self::FiveMinutes),
            "1h" => Some(Self::OneHour),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }

    pub fn duration(self) -> Duration {
        match self {
            Self::FiveMinutes => Duration::from_secs(5 * 60),
            Self::OneHour => Duration::from_secs(60 * 60),
        }
    }
}

/// A system prompt block; `cache` puts an ephemeral cache breakpoint on it, see [`Request::cache_ttl`].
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
    /// The lifetime of every cache breakpoint of the request. One for all: Anthropic refuses a longer one behind
    /// a shorter one. Providers that cache by themselves ignore it.
    pub cache_ttl: CacheTtl,
    /// Tokens the caller can still afford. Retried attempts that were billed count against it; once they
    /// reach it the provider stops retrying and returns the error. `None`: no limit.
    pub token_allowance: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    /// The parsed input object. `{}` when `invalid` is set (the same placeholder the
    /// replayable block in [`Response::blocks`] carries).
    pub input: Value,
    /// `Some` when the completed input was not valid JSON or not a JSON object: the reason
    /// followed by the raw text received. Do not run the tool; answer it with an
    /// `is_error` [`Message::ToolResult`] carrying this text so the model can retry.
    pub invalid: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    /// A safety refusal. Not an error. A refusal can cut a tool call off mid-input and the
    /// API treats the partial output as incomplete, so `Response::tool_uses` is empty and
    /// every `tool_use` block, finished or not, is removed from `Response::blocks`
    /// (an unpaired `tool_use` could not be answered with a `tool_result`).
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

/// What one provider call billed: the counts, which of them were reported, and the cost.
/// Failed calls carry it too ([`LlmError::billing`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Billing {
    pub usage: Usage,
    pub known: UsageKnown,
    /// Cost in USD as the provider reports it (OpenRouter `usage.cost`), if it does.
    pub reported_cost_usd: Option<f64>,
    /// The provider's own total, for when the parts are missing.
    pub total_tokens: Option<u64>,
    /// How many of the cache writes are known to be 5-minute writes (Anthropic reports the split by lifetime).
    /// The rest of `usage.cache_write` may be 1-hour writes, which cost more.
    pub cache_write_5m: u64,
}

impl Billing {
    /// A call that was billed in an amount nobody knows.
    pub(crate) fn unknown() -> Self {
        Self {
            usage: Usage::default(),
            known: UsageKnown::NONE,
            reported_cost_usd: None,
            total_tokens: None,
            cache_write_5m: 0,
        }
    }

    /// Anthropic reports every count and no cost.
    pub fn anthropic(usage: Usage) -> Self {
        Self { usage, known: UsageKnown::ALL, reported_cost_usd: None, total_tokens: None, cache_write_5m: 0 }
    }

    /// Tokens this call counts against a token budget: input, cache and output when the
    /// provider reported input and output, else its own total, else unknown. Never less than either:
    /// a total below the parts the provider did report contradicts them, and parts below a later
    /// total are stale, so the larger of the two counts.
    pub fn budget_tokens(&self) -> Option<u64> {
        let u = &self.usage;
        let parts = [
            (self.known.input, u.input),
            (self.known.output, u.output),
            (self.known.cache_read, u.cache_read),
            (self.known.cache_write, u.cache_write),
        ];
        let known_sum = parts.iter().filter(|(known, _)| *known).fold(0u64, |a, (_, n)| a.saturating_add(*n));
        if self.known.input && self.known.output {
            let sum =
                u.input.saturating_add(u.cache_read).saturating_add(u.cache_write).saturating_add(u.output);
            Some(self.total_tokens.map_or(sum, |total| total.max(sum)))
        } else {
            self.total_tokens.map(|total| total.max(known_sum))
        }
    }
}

/// Which parts of a [`Usage`] the provider actually reported. A field it did not report is
/// unknown, which is not the same as 0: logs and tables show it as null.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageKnown {
    pub input: bool,
    pub output: bool,
    pub cache_read: bool,
    pub cache_write: bool,
}

impl UsageKnown {
    pub const ALL: Self = Self { input: true, output: true, cache_read: true, cache_write: true };
    pub const NONE: Self = Self { input: false, output: false, cache_read: false, cache_write: false };

    /// Whether every count that `needed` marks is reported here.
    pub fn covers(self, needed: Self) -> bool {
        (!needed.input || self.input)
            && (!needed.output || self.output)
            && (!needed.cache_read || self.cache_read)
            && (!needed.cache_write || self.cache_write)
    }

    /// Known only where both are.
    pub fn and(self, other: Self) -> Self {
        Self {
            input: self.input && other.input,
            output: self.output && other.output,
            cache_read: self.cache_read && other.cache_read,
            cache_write: self.cache_write && other.cache_write,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub id: String,
    pub model: String,
    /// Raw content blocks, to be replayed unchanged in [`Message::Assistant`]. Every
    /// `tool_use` block here has a `tool_uses` entry to answer, and its `input` is always a
    /// valid JSON object (`{}` for an invalid input, see [`ToolUse::invalid`]); on
    /// [`StopReason::Refusal`] the `tool_use` blocks are dropped. Thinking blocks and text
    /// are byte-for-byte what the stream carried; `tool_use.input` is re-serialized by
    /// serde_json (sorted keys, normalized numbers), which the API accepts: only thinking
    /// blocks are signed.
    pub blocks: Vec<Value>,
    /// Concatenated `text` blocks.
    pub text: String,
    pub tool_uses: Vec<ToolUse>,
    pub stop_reason: StopReason,
    pub usage: Usage,
    /// Which fields of `usage` were reported; the others are 0 in `usage` but unknown.
    pub known: UsageKnown,
    /// Cost in USD as the provider reports it (OpenRouter `usage.cost`), if it does.
    pub reported_cost_usd: Option<f64>,
    /// The provider's own total, for when the parts are missing.
    pub total_tokens: Option<u64>,
    /// How many of the cache writes are known to be 5-minute writes (see [`Billing::cache_write_5m`]).
    pub cache_write_5m: u64,
    /// Earlier attempts of this call that failed and were retried, but were billed.
    pub earlier_attempts: Vec<Billing>,
}

impl Response {
    pub fn billing(&self) -> Billing {
        Billing {
            usage: self.usage,
            known: self.known,
            reported_cost_usd: self.reported_cost_usd,
            total_tokens: self.total_tokens,
            cache_write_5m: self.cache_write_5m,
        }
    }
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
    /// every ~25 ms in every phase (connect, response head, body, retry back-off) and between
    /// stream events, and yields
    /// [`LlmError::Cancelled`]. Errors after `message_start` carry the usage so far
    /// ([`LlmError::usage`]).
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError>;

    /// [`Provider::send`] that also reports every request it makes for the call, retried ones included (see
    /// [`Attempt`]). The default is for a provider that makes one request per call.
    fn send_reporting(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
        on_attempt: &mut dyn FnMut(Attempt),
    ) -> Result<Response, LlmError> {
        on_attempt(Attempt::Sent { answer_began: false });
        self.send(req, cancel, on_event)
    }

    /// The most tokens an answer of `model` can have when a request asks for `wanted`.
    fn answer_limit(&self, _model: &str, wanted: u32) -> u32 {
        wanted
    }

    /// The counts [`Provider::price`] cannot do without: a call that did not report one of them has
    /// no price from the table. The default is input and output. An absent cache count does not
    /// count: Anthropic's convention is that an absent cache field means no cache tokens were billed,
    /// and an OpenAI-compatible server that omits `cached_tokens` gets the whole prompt priced as
    /// uncached input, an upper bound. The count itself stays unknown in the logs. A provider whose
    /// price cannot be bounded without a count (cache writes it reports and charges for) names it here.
    fn price_inputs(&self) -> UsageKnown {
        UsageKnown { cache_read: false, cache_write: false, ..UsageKnown::ALL }
    }

    /// Cost in USD from this provider's price table, `None` when the model has no known
    /// price. The default is the Anthropic table; other providers say where their prices
    /// apply. A cost the provider reports itself is [`Response::reported_cost_usd`].
    fn price(&self, model: &str, usage: &Usage) -> Option<f64> {
        cost_usd(model, usage)
    }

    /// Like [`Provider::price`], for a whole billing: what a provider prices by more than the counts (the
    /// lifetime of a cache write) it reads from the billing.
    fn price_billing(&self, model: &str, billing: &Billing) -> Option<f64> {
        self.price(model, &billing.usage)
    }
}

/// (input, output, cache read) in USD per million tokens, as of December 2026. `prompt` is the call's
/// prompt size in tokens (input + cache reads + cache writes), which selects Haiku 5.5's price tier.
/// Without a cache read price, a read costs 0.1x input.
fn prices(model: &str, prompt: u64) -> Option<(f64, f64, Option<f64>)> {
    match model {
        "claude-haiku-5-5" if prompt <= 100_000 => Some((0.10, 0.50, None)),
        "claude-haiku-5-5" => Some((0.50, 2.50, None)),
        "claude-haiku-4-5" => Some((1.00, 5.00, None)),
        "claude-sonnet-5-6" | "claude-sonnet-5-5" => Some((2.00, 10.00, Some(0.10))),
        "claude-sonnet-5" => Some((2.00, 10.00, None)),
        "claude-sonnet-4-6" => Some((3.00, 15.00, None)),
        "claude-opus-5-6" | "claude-opus-5-5" => Some((4.00, 20.00, Some(0.20))),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" => {
            Some((5.00, 25.00, None))
        }
        "claude-fable-5-2" => Some((8.00, 40.00, Some(0.20))),
        "claude-fable-5-1" => Some((10.00, 50.00, Some(0.25))),
        "claude-fable-5" => Some((10.00, 50.00, None)),
        _ => None,
    }
}

/// Cost of one response in USD, or `None` for an unknown model. Cache writes are priced
/// at the 5-minute rate (1.25x input); cache reads at 0.1x input unless a price is listed.
/// Claude Haiku 5.5 costs $0.10 / $0.50 per million up to a 100K-token prompt and
/// $0.50 / $2.50 above it, applied to the whole call.
pub fn cost_usd(model: &str, usage: &Usage) -> Option<f64> {
    cost_usd_by_lifetime(model, usage, usage.cache_write)
}

/// Like [`cost_usd`], with `cache_write_5m` of the cache writes known to be 5-minute writes (1.25x input). The
/// rest may be 1-hour writes, which Anthropic charges 2x input for: priced at that rate, an upper bound.
pub fn cost_usd_by_lifetime(model: &str, usage: &Usage, cache_write_5m: u64) -> Option<f64> {
    let prompt = usage.input.saturating_add(usage.cache_read).saturating_add(usage.cache_write);
    let (input, output, read) = prices(model, prompt)?;
    let read = read.unwrap_or(input * 0.1);
    let short = cache_write_5m.min(usage.cache_write);
    let long = usage.cache_write - short;
    let total = usage.input as f64 * input
        + usage.output as f64 * output
        + usage.cache_read as f64 * read
        + short as f64 * input * 1.25
        + long as f64 * input * 2.0;
    Some(total / 1_000_000.0)
}
