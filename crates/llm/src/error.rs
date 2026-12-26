use std::fmt;
use std::time::Duration;

use crate::{Billing, Usage};

/// Everything a provider call can fail with. No variant ever carries a credential.
#[derive(Debug, Clone, PartialEq)]
pub enum LlmError {
    /// Neither `ANTHROPIC_API_KEY` nor `ANTHROPIC_AUTH_TOKEN` is set.
    MissingCredentials,
    /// A provider cannot be set up from the environment: a malformed base URL, a key that is too short. Never
    /// carries a key.
    Setup(String),
    /// This environment does not have the provider: no such provider, or its key or base URL variable is not set.
    /// A role's chain passes such a model over; every other [`LlmError::Setup`] is a mistake to correct.
    NotConfigured(String),
    /// HTTP 401 or 403.
    Auth(String),
    /// HTTP 429 that a later attempt can succeed. `retry_after` is capped at one day. `message`: what the provider
    /// said, on one line, and after how many attempts ader gave up.
    RateLimited { retry_after: Option<Duration>, message: String },
    /// HTTP 429 with `error.details.error_code == "enforced_spend_limit_reached"`: the
    /// account's spend cap, not a rate limit. Never retried; requests fail until access resumes.
    SpendLimitReached(String),
    /// HTTP 529 or 503 (or an `overloaded_error` stream event, which has no status: 529).
    Overloaded { status: u16 },
    /// HTTP 400, or a request rejected locally before sending (more than 4 cache
    /// breakpoints, empty user text): the request itself is wrong, retrying will not help.
    InvalidRequest(String),
    /// Any other API error response.
    Api { status: u16, kind: String, message: String },
    /// Could not connect, send, or read the response head.
    Network(String),
    /// An `error` event or a broken connection after the stream had started.
    Stream(String),
    /// `max_tokens` was reached in a turn with a tool call, so the tool input may be
    /// truncated and the block cannot be replayed. The turn is lost; retry with a higher
    /// `max_tokens`. (Tool input that is complete but not valid JSON is not an error: see
    /// [`ToolUse::invalid`](crate::ToolUse::invalid).)
    ToolInput(String),
    /// The `cancel` flag was set.
    Cancelled,
    /// As [`LlmError::WithUsage`], for providers that also report which counts they sent and
    /// what the call cost (a billed call is accounted for even though it failed).
    Billed { error: Box<LlmError>, billing: Billing },
    /// The call succeeded or failed only after earlier attempts of it (retries) that were billed too:
    /// `earlier` lists them, oldest first, the failure of the last attempt is `error`.
    Retried { error: Box<LlmError>, earlier: Vec<Billing> },
    /// Wraps any error that happened after `message_start`, with the usage seen up to
    /// then: the API bills those tokens. Match on [`LlmError::kind`] to classify.
    /// Errors before `message_start` (HTTP errors, connection failures) are never wrapped.
    WithUsage { error: Box<LlmError>, usage: Usage },
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCredentials => {
                f.write_str("no credentials: set ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN")
            }
            Self::Setup(m) | Self::NotConfigured(m) => f.write_str(m),
            Self::Auth(m) => write!(f, "authentication failed: {m}"),
            Self::RateLimited { retry_after, message } => {
                f.write_str("rate limited (HTTP 429), try again ")?;
                match retry_after {
                    Some(d) if !d.is_zero() => write!(f, "in {} s: {message}", d.as_secs()),
                    _ => write!(f, "later: {message}"),
                }
            }
            Self::SpendLimitReached(m) => write!(f, "spend limit reached: {m}"),
            Self::Overloaded { status } => write!(f, "API overloaded (HTTP {status})"),
            Self::InvalidRequest(m) => write!(f, "invalid request: {m}"),
            Self::Api { status, kind, message } => write!(f, "API error {status} ({kind}): {message}"),
            Self::Network(m) => write!(f, "network error: {m}"),
            Self::Stream(m) => write!(f, "stream error: {m}"),
            Self::ToolInput(m) => write!(f, "bad tool input: {m}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::WithUsage { error, .. } | Self::Billed { error, .. } | Self::Retried { error, .. } => {
                error.fmt(f)
            }
        }
    }
}

impl std::error::Error for LlmError {}

impl LlmError {
    /// Tokens billed before the error, for errors after `message_start`.
    pub fn usage(&self) -> Option<&Usage> {
        match self {
            Self::WithUsage { usage, .. } => Some(usage),
            Self::Billed { billing, .. } => Some(&billing.usage),
            Self::Retried { error, .. } => error.usage(),
            _ => None,
        }
    }

    /// The underlying error with any usage wrapper removed.
    pub fn kind(&self) -> &LlmError {
        match self {
            Self::WithUsage { error, .. } | Self::Billed { error, .. } | Self::Retried { error, .. } => {
                error.kind()
            }
            other => other,
        }
    }

    fn kind_mut(&mut self) -> &mut LlmError {
        match self {
            Self::WithUsage { error, .. } | Self::Billed { error, .. } | Self::Retried { error, .. } => {
                error.kind_mut()
            }
            other => other,
        }
    }

    /// Says after how many attempts a rate limit ended the call.
    pub(crate) fn after(mut self, attempts: u32) -> Self {
        if let Self::RateLimited { message, .. } = self.kind_mut() {
            let plural = if attempts == 1 { "" } else { "s" };
            *message = format!("{message} ({attempts} attempt{plural})");
        }
        self
    }

    /// Adds what the user has to look at: the variable `key` that the credential came from (`sent`: there is one), or
    /// the option that names `model`. A 404 that speaks of no model is about the address.
    pub(crate) fn with_advice(mut self, key: &str, sent: bool, model: &str) -> Self {
        match self.kind_mut() {
            Self::Auth(m) if sent => m.push_str(&format!("; check the key in {key}")),
            Self::Auth(m) => m.push_str(&format!("; no key was sent, set {key}")),
            Self::Api { status: 404, message, .. } if says(message, "model") || says(message, model) => {
                message.push_str("; check `--model`, or `use` under [model] in ader.toml");
            }
            _ => {}
        }
        self
    }

    /// What the failed call billed, which counts were reported and its cost, if any of it is
    /// known. A plain [`LlmError::WithUsage`] means the Anthropic shape: all counts known, no cost.
    pub fn billing(&self) -> Option<Billing> {
        match self {
            Self::Billed { billing, .. } => Some(*billing),
            Self::WithUsage { usage, .. } => Some(Billing::anthropic(*usage)),
            Self::Retried { error, .. } => error.billing(),
            _ => None,
        }
    }

    /// Every billed attempt of the call that failed: the earlier retried ones, then the last.
    pub fn billings(&self) -> Vec<Billing> {
        match self {
            Self::Retried { error, earlier } => earlier.iter().copied().chain(error.billing()).collect(),
            other => other.billing().into_iter().collect(),
        }
    }

    pub fn with_earlier(self, earlier: Vec<Billing>) -> Self {
        if earlier.is_empty() {
            self
        } else {
            Self::Retried { error: Box::new(self), earlier }
        }
    }

    pub(crate) fn with_billing(self, billing: Billing) -> Self {
        match self {
            Self::WithUsage { .. } | Self::Billed { .. } | Self::Retried { .. } => self,
            error => Self::Billed { error: Box::new(error), billing },
        }
    }

    /// Applies `f` to every text the error carries (used to remove credentials).
    pub(crate) fn redact(self, f: &dyn Fn(&str) -> String) -> Self {
        match self {
            Self::Auth(m) => Self::Auth(f(&m)),
            Self::RateLimited { retry_after, message } => {
                Self::RateLimited { retry_after, message: f(&message) }
            }
            Self::SpendLimitReached(m) => Self::SpendLimitReached(f(&m)),
            Self::InvalidRequest(m) => Self::InvalidRequest(f(&m)),
            Self::Api { status, kind, message } => Self::Api { status, kind: f(&kind), message: f(&message) },
            Self::Network(m) => Self::Network(f(&m)),
            Self::Stream(m) => Self::Stream(f(&m)),
            Self::ToolInput(m) => Self::ToolInput(f(&m)),
            Self::Setup(m) => Self::Setup(f(&m)),
            Self::NotConfigured(m) => Self::NotConfigured(f(&m)),
            Self::WithUsage { error, usage } => Self::WithUsage { error: Box::new(error.redact(f)), usage },
            Self::Billed { error, billing } => Self::Billed { error: Box::new(error.redact(f)), billing },
            Self::Retried { error, earlier } => Self::Retried { error: Box::new(error.redact(f)), earlier },
            other => other,
        }
    }

    /// Worth another attempt, provided nothing was delivered to the caller yet.
    pub fn is_retryable(&self) -> bool {
        match self.kind() {
            Self::RateLimited { .. } | Self::Overloaded { .. } | Self::Network(_) => true,
            Self::Api { status, .. } => *status >= 500,
            _ => false,
        }
    }

    /// Map an API error (HTTP or stream event) to a variant. Branches on status,
    /// `error.type` and `error.details.error_code`, never on the human-readable message.
    pub(crate) fn from_api(
        status: u16,
        kind: &str,
        code: Option<&str>,
        message: String,
        retry_after: Option<Duration>,
    ) -> Self {
        let status = if status == 0 { status_for_kind(kind) } else { status };
        match status {
            401 | 403 => Self::Auth(message),
            429 if code == Some("enforced_spend_limit_reached") => Self::SpendLimitReached(message),
            429 => {
                let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
                Self::RateLimited { retry_after, message }
            }
            529 => Self::Overloaded { status },
            400 => Self::InvalidRequest(message),
            _ => Self::Api { status, kind: kind.to_owned(), message },
        }
    }
}

/// Whether `text` has `word`, in either case, as a word of its own.
fn says(text: &str, word: &str) -> bool {
    let (text, word) = (text.to_lowercase(), word.to_lowercase());
    let part = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    text.match_indices(&word)
        .any(|(at, _)| !text[..at].ends_with(part) && !text[at + word.len()..].starts_with(part))
}

fn status_for_kind(kind: &str) -> u16 {
    match kind {
        "invalid_request_error" => 400,
        "authentication_error" => 401,
        "permission_error" => 403,
        "not_found_error" => 404,
        "rate_limit_error" => 429,
        "api_error" => 500,
        "overloaded_error" => 529,
        _ => 0,
    }
}
