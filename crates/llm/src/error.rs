use std::fmt;
use std::time::Duration;

/// Everything a provider call can fail with. No variant ever carries a credential.
#[derive(Debug, Clone, PartialEq)]
pub enum LlmError {
    /// Neither `ANTHROPIC_API_KEY` nor `ANTHROPIC_AUTH_TOKEN` is set.
    MissingCredentials,
    /// HTTP 401 or 403.
    Auth(String),
    /// HTTP 429.
    RateLimited { retry_after: Option<Duration> },
    /// HTTP 529 (or an `overloaded_error` stream event).
    Overloaded,
    /// HTTP 400: the request itself is wrong, retrying will not help.
    InvalidRequest(String),
    /// Any other API error response.
    Api { status: u16, kind: String, message: String },
    /// Could not connect, send, or read the response head.
    Network(String),
    /// An `error` event or a broken connection after the stream had started.
    Stream(String),
    /// A tool input that is not valid JSON or was cut off by `max_tokens`.
    /// The turn is lost; retry with a higher `max_tokens`.
    ToolInput(String),
    /// The `cancel` flag was set.
    Cancelled,
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCredentials => {
                f.write_str("no credentials: set ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN")
            }
            Self::Auth(m) => write!(f, "authentication failed: {m}"),
            Self::RateLimited { retry_after: Some(d) } => {
                write!(f, "rate limited, retry after {}s", d.as_secs())
            }
            Self::RateLimited { retry_after: None } => f.write_str("rate limited"),
            Self::Overloaded => f.write_str("API overloaded"),
            Self::InvalidRequest(m) => write!(f, "invalid request: {m}"),
            Self::Api { status, kind, message } => write!(f, "API error {status} ({kind}): {message}"),
            Self::Network(m) => write!(f, "network error: {m}"),
            Self::Stream(m) => write!(f, "stream error: {m}"),
            Self::ToolInput(m) => write!(f, "bad tool input: {m}"),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for LlmError {}

impl LlmError {
    /// Worth another attempt, provided nothing was delivered to the caller yet.
    pub(crate) fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Overloaded | Self::Network(_) => true,
            Self::Api { status, .. } => *status >= 500,
            _ => false,
        }
    }

    /// Map an API error (HTTP or stream event) to a variant. Branches on status and
    /// `error.type`, never on the human-readable message.
    pub(crate) fn from_api(status: u16, kind: &str, message: String, retry_after: Option<Duration>) -> Self {
        let status = if status == 0 { status_for_kind(kind) } else { status };
        match status {
            401 | 403 => Self::Auth(message),
            429 => Self::RateLimited { retry_after },
            529 => Self::Overloaded,
            400 => Self::InvalidRequest(message),
            _ => Self::Api { status, kind: kind.to_owned(), message },
        }
    }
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
