//! Blocking HTTP transport shared by the providers: a worker thread per request so that the
//! caller can poll `cancel` in every phase, `retry-after` parsing and the retry loop.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ureq::tls::TlsConfig;

use crate::error::LlmError;
use crate::{Billing, Response, StreamEvent};

pub(crate) const MAX_RETRIES: u32 = 2;
pub(crate) const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);
pub(crate) const ERROR_BODY_LIMIT: usize = 64 * 1024;
/// Upper bound kept for a `retry-after` header (one day); far below `Duration`'s range.
pub(crate) const MAX_RETRY_AFTER_SECS: f64 = 86_400.0;
/// How often a blocked wait looks at the cancel flag.
pub(crate) const CANCEL_POLL: Duration = Duration::from_millis(25);

pub(crate) fn new_agent() -> ureq::Agent {
    // rustls deprecates the ring provider only for lacking post-quantum key exchange;
    // classical X25519/P-256 is what we can offer without aws-lc.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = TlsConfig::builder().unversioned_rustls_crypto_provider(Arc::new(provider)).build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        // A redirect would replay our credential header to another host.
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .new_agent()
}

/// A failed attempt plus the server's `retry-after` hint, which applies to 429, 529 and 5xx.
pub(crate) struct Failure {
    pub(crate) error: LlmError,
    pub(crate) retry_after: Option<Duration>,
}

impl From<LlmError> for Failure {
    fn from(error: LlmError) -> Self {
        Self { error, retry_after: None }
    }
}

/// Everything one HTTP request needs, owned, so that it can run on a worker thread.
pub(crate) struct Call {
    pub(crate) agent: ureq::Agent,
    pub(crate) url: String,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct Head {
    pub(crate) status: u16,
    pub(crate) retry_after: Option<Duration>,
}

enum Item {
    Head(Result<Head, LlmError>),
    Chunk(std::io::Result<Vec<u8>>),
}

/// Runs the whole request (connect, send, response head, body reads) on a worker thread, so
/// the caller can poll `cancel` in every phase. Dropping this drops the receiver, which ends
/// the worker at its next send. A worker still parked in connect or in a read when the
/// request is cancelled is detached, not joined, and does not delay process exit. It owns only
/// a clone of the agent, the URL, the headers (credential included) and the request body, and
/// touches nothing of the caller's. It ends when the 10 s connect timeout or the 60 s read
/// timeout fires or the server closes the connection, and drops the socket then. Until
/// then it can hold one connection open and, if the server answers late, read a response
/// into a channel nobody reads: at most one such thread per cancelled request.
/// Turns an HTTP error status, its raw body and a Retry-After into an error.
pub(crate) type Classify<'a> = dyn Fn(u16, &[u8], Option<Duration>) -> LlmError + 'a;

pub(crate) struct Chunks {
    rx: Receiver<Item>,
}

impl Chunks {
    /// Sends the request and returns the body of a successful response. An HTTP error status
    /// becomes a [`Failure`] through `classify` (status, raw body, retry-after).
    pub(crate) fn open(call: Call, cancel: &AtomicBool, classify: &Classify) -> Result<Self, Failure> {
        let chunks = Self::spawn(call)?;
        let head = chunks.head(cancel)?;
        if head.status < 300 {
            return Ok(chunks);
        }
        let mut raw = Vec::new();
        // A failed read leaves a short body; the status alone still classifies the error.
        // A cancel is not an API error, though.
        while raw.len() < ERROR_BODY_LIMIT {
            match chunks.next(cancel) {
                Ok(Some(c)) => raw.extend_from_slice(&c),
                Err(LlmError::Cancelled) => return Err(LlmError::Cancelled.into()),
                _ => break,
            }
        }
        raw.truncate(ERROR_BODY_LIMIT);
        Err(Failure { error: classify(head.status, &raw, head.retry_after), retry_after: head.retry_after })
    }

    fn spawn(call: Call) -> Result<Self, LlmError> {
        // Small bound: a slow consumer pushes back on the socket instead of buffering.
        let (tx, rx) = mpsc::sync_channel(4);
        thread::Builder::new()
            .name("ader-llm-request".into())
            .spawn(move || {
                let mut req = call.agent.post(&call.url);
                for (name, value) in &call.headers {
                    req = req.header(*name, value);
                }
                let resp = match req.send(&call.body[..]) {
                    Ok(resp) => resp,
                    Err(e) => {
                        let _ = tx.send(Item::Head(Err(LlmError::Network(e.to_string()))));
                        return;
                    }
                };
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after);
                let head = Head { status: resp.status().as_u16(), retry_after };
                if tx.send(Item::Head(Ok(head))).is_err() {
                    return;
                }
                let mut reader = resp.into_body().into_reader();
                let mut buf = [0u8; 8192];
                loop {
                    let msg = match reader.read(&mut buf) {
                        // An empty chunk marks the end of the body.
                        Ok(0) => Ok(Vec::new()),
                        Ok(n) => Ok(buf[..n].to_vec()),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => Err(e),
                    };
                    let last = !matches!(&msg, Ok(c) if !c.is_empty());
                    if tx.send(Item::Chunk(msg)).is_err() || last {
                        return;
                    }
                }
            })
            .map_err(|e| LlmError::Network(format!("cannot start request thread: {e}")))?;
        Ok(Self { rx })
    }

    fn recv(&self, cancel: &AtomicBool) -> Result<Item, LlmError> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(LlmError::Cancelled);
            }
            match self.rx.recv_timeout(CANCEL_POLL) {
                Ok(item) => return Ok(item),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(LlmError::Stream("request thread stopped".into()));
                }
            }
        }
    }

    /// Status and headers of the response.
    fn head(&self, cancel: &AtomicBool) -> Result<Head, LlmError> {
        match self.recv(cancel)? {
            Item::Head(head) => head,
            Item::Chunk(_) => Err(LlmError::Stream("body before the response head".into())),
        }
    }

    /// Next chunk, `None` at the end of the body.
    pub(crate) fn next(&self, cancel: &AtomicBool) -> Result<Option<Vec<u8>>, LlmError> {
        match self.recv(cancel)? {
            Item::Chunk(Ok(c)) if c.is_empty() => Ok(None),
            Item::Chunk(Ok(c)) => Ok(Some(c)),
            Item::Chunk(Err(e)) => Err(LlmError::Stream(format!("read failed: {e}"))),
            Item::Head(_) => Err(LlmError::Stream("a second response head".into())),
        }
    }
}

/// Runs `attempt` until it succeeds, fails for good, or the retries are used up. Once the
/// caller has seen output, a retry would duplicate it, so that ends the retrying too.
///
/// A failed attempt can have been billed (usage in an error event or body). Each such attempt is
/// kept and handed back with the result (`Response::earlier_attempts`, `LlmError::Retried`), so the
/// caller books every attempt. Before a retry the billed tokens of the attempts so far are checked
/// against `allowance`; an attempt whose tokens are unknown ends the retrying too, because the
/// allowance could not be enforced.
pub(crate) fn with_retries(
    backoff: Duration,
    cancel: &AtomicBool,
    sink: &mut Sink<'_>,
    allowance: Option<u64>,
    mut attempt: impl FnMut(&mut Sink<'_>) -> Result<Response, Failure>,
) -> Result<Response, LlmError> {
    let mut tries = 0;
    let mut earlier: Vec<Billing> = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled.with_earlier(earlier));
        }
        match attempt(sink) {
            Ok(mut r) => {
                r.earlier_attempts = earlier;
                return Ok(r);
            }
            Err(f) if sink.count == 0 && f.error.is_retryable() && tries < MAX_RETRIES => {
                let own = f.error.billing();
                let spent = earlier
                    .iter()
                    .chain(own.iter())
                    .try_fold(0u64, |a, b| b.budget_tokens().map(|n| a.saturating_add(n)));
                let affordable = match (allowance, spent) {
                    (Some(limit), Some(spent)) => spent < limit,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                if !affordable {
                    return Err(f.error.with_earlier(earlier));
                }
                earlier.extend(own);
                let wait = match f.retry_after {
                    Some(d) => d.min(MAX_RETRY_WAIT),
                    None => backoff.saturating_mul(1 << tries),
                };
                tries += 1;
                sleep(wait, cancel).map_err(|e| e.with_earlier(std::mem::take(&mut earlier)))?;
            }
            Err(f) => return Err(f.error.with_earlier(earlier)),
        }
    }
}

pub(crate) fn sleep(total: Duration, cancel: &AtomicBool) -> Result<(), LlmError> {
    let mut left = total;
    while !left.is_zero() {
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }
        let step = left.min(CANCEL_POLL);
        thread::sleep(step);
        left -= step;
    }
    Ok(())
}

pub(crate) fn parse_retry_after(v: &str) -> Option<Duration> {
    // Only the delta-seconds form; an HTTP-date falls back to our own backoff.
    let secs: f64 = v.trim().parse().ok()?;
    // Clamp before converting: `from_secs_f64` panics beyond Duration's range.
    (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs.min(MAX_RETRY_AFTER_SECS)))
}

/// Counts events handed to the caller so retries know whether output was already seen.
pub(crate) struct Sink<'a> {
    pub(crate) f: &'a mut dyn FnMut(StreamEvent<'_>),
    pub(crate) count: usize,
}

impl Sink<'_> {
    pub(crate) fn emit(&mut self, ev: StreamEvent<'_>) {
        self.count += 1;
        (self.f)(ev);
    }
}

/// `text` with every secret (and its whitespace-trimmed form) replaced by `[redacted]`. Error
/// bodies come from the server, which can echo request headers back.
/// Secrets shorter than this are replaced only as whole words, so that prose which happens to contain
/// the same letters is not mangled; the configured key itself is always removed.
const WORD_ONLY_BELOW: usize = 8;

pub(crate) fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut forms: Vec<&str> =
        secrets.iter().flat_map(|s| [s.as_str(), s.trim()]).filter(|s| !s.is_empty()).collect();
    forms.sort_by_key(|s| std::cmp::Reverse(s.len()));
    forms.dedup();
    let mut out = text.to_owned();
    for s in forms {
        out = if s.len() < WORD_ONLY_BELOW { replace_word(&out, s) } else { out.replace(s, "[redacted]") };
    }
    out
}

fn replace_word(text: &str, word: &str) -> String {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(word) {
        let before = rest[..at].chars().next_back();
        let after = rest[at + word.len()..].chars().next();
        let standalone = !before.is_some_and(is_word) && !after.is_some_and(is_word);
        out.push_str(&rest[..at]);
        out.push_str(if standalone { "[redacted]" } else { word });
        rest = &rest[at + word.len()..];
    }
    out.push_str(rest);
    out
}

/// The values to remove from errors for a credential as the environment held it.
pub(crate) fn secret_forms(raw: &str) -> Vec<String> {
    vec![raw.to_owned(), raw.trim().to_owned()]
}

/// A base URL is `http(s)://host[:port][/path]`. Userinfo, a query or a fragment could carry a
/// credential into logs and error texts, so they are refused (the message does not quote the URL).
pub(crate) fn checked_base(name: &str, url: &str) -> Result<String, LlmError> {
    let authority = url.split_once("://").map_or("", |(_, rest)| rest.split('/').next().unwrap_or(""));
    if url.contains('?') || url.contains('#') || authority.contains('@') {
        return Err(LlmError::Setup(format!("{name} must not contain credentials, a query or a fragment")));
    }
    let ok = (url.starts_with("http://") || url.starts_with("https://"))
        && !url.contains(char::is_whitespace)
        && !authority.is_empty();
    if ok {
        Ok(url.trim_end_matches('/').to_owned())
    } else {
        Err(LlmError::Setup(format!("{name} must be an http:// or https:// URL")))
    }
}

/// The URL without userinfo, query and fragment, for `Debug` output.
pub(crate) fn safe_url(url: &str) -> String {
    let url = url.split(['?', '#']).next().unwrap_or("");
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
            let host = authority.rsplit('@').next().unwrap_or("");
            if path.is_empty() {
                format!("{scheme}://{host}")
            } else {
                format!("{scheme}://{host}/{path}")
            }
        }
        None => "<url>".to_owned(),
    }
}

/// A provider-supplied word (a finish or stop reason) that is safe to print and to log: short
/// lowercase words and underscores only. Anything else, which could be anything a server chose
/// to send, becomes `<unrecognized>`.
pub(crate) fn plain_word(s: &str) -> String {
    let ok =
        !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_' || b == b'-');
    if ok {
        s.to_owned()
    } else {
        "<unrecognized>".to_owned()
    }
}
