//! Blocking HTTP transport shared by the providers: a worker thread per request so that the
//! caller can poll `cancel` in every phase, `retry-after` parsing and the retry loop.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ureq::tls::TlsConfig;
use ureq::{Proxy, SendBody};

use crate::error::LlmError;
use crate::sse::SseParser;
use crate::{Attempt, Billing, Response, StreamEvent};

pub(crate) const MAX_RETRIES: u32 = 2;
pub(crate) const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);
pub(crate) const ERROR_BODY_LIMIT: usize = 64 * 1024;
/// Upper bound kept for a `retry-after` header (one day); far below `Duration`'s range.
pub(crate) const MAX_RETRY_AFTER_SECS: f64 = 86_400.0;
/// How often a blocked wait looks at the cancel flag.
pub(crate) const CANCEL_POLL: Duration = Duration::from_millis(25);

/// The HTTP client of the requests ader makes besides those to a model (the MCP client): TLS by rustls, no
/// redirects, the proxy of the credential store, an error status is a response.
pub fn http_agent() -> ureq::Agent {
    new_agent(true)
}

pub(crate) fn new_agent(detect_proxy: bool) -> ureq::Agent {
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
        // A peer that accepts the connection and stops reading would hold the request thread (and its
        // body) in the write for ever: a cancel cannot reach a blocked write.
        .timeout_send_body(Some(Duration::from_secs(120)))
        .proxy(if detect_proxy { proxy_from(&ader_credentials::var) } else { None })
        .build()
        .new_agent()
}

/// The proxy the environment names, in the order ureq reads it, but through the credential store:
/// a launcher may hand the proxy (which can carry a password) over a descriptor and not in the
/// environment, and ureq itself would only look at the environment.
fn proxy_from(get: &dyn Fn(&str) -> Option<String>) -> Option<Proxy> {
    let no_proxy = get("NO_PROXY").or_else(|| get("no_proxy")).unwrap_or_default();
    ["ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
        .into_iter()
        .filter_map(get)
        .find_map(|url| {
            let parsed = Proxy::new(&url).ok()?;
            let mut b = Proxy::builder(parsed.protocol())
                .host(parsed.host())
                .port(parsed.port())
                .resolve_target(parsed.resolve_target());
            if let Some(user) = parsed.username() {
                b = b.username(user);
            }
            if let Some(password) = parsed.password() {
                b = b.password(password);
            }
            for expr in no_proxy.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                b = b.no_proxy(expr);
            }
            b.build().ok()
        })
}

/// A failed attempt plus the server's `retry-after` hint, which applies to 429, 529 and 5xx.
pub(crate) struct Failure {
    pub(crate) error: LlmError,
    pub(crate) retry_after: Option<Duration>,
    /// A cancel came before the request left: there was no request.
    pub(crate) unsent: bool,
}

impl From<LlmError> for Failure {
    fn from(error: LlmError) -> Self {
        Self { error, retry_after: None, unsent: false }
    }
}

/// Everything one HTTP request needs, owned, so that it can run on a worker thread.
pub(crate) struct Call {
    pub(crate) agent: ureq::Agent,
    pub(crate) url: String,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: Vec<u8>,
    pub(crate) provider: &'static str,
    /// The variable the base URL comes from, if it is not the provider's own.
    pub(crate) base_var: Option<&'static str>,
}

impl Call {
    /// Where the request goes, for error texts. Never a path, a query or user info: they can hold a credential.
    fn place(&self) -> String {
        let mut place = format!("{} at {}", self.provider, safe_url(&self.url));
        if let Some(var) = self.base_var {
            place.push_str(&format!(" ({var})"));
        }
        let direct = |proxy: &Proxy| self.url.parse().is_ok_and(|uri| proxy.is_no_proxy(&uri));
        if let Some(proxy) = self.agent.config().proxy().filter(|proxy| !direct(proxy)) {
            place.push_str(&format!(" through the proxy {}:{}", proxy.host(), proxy.port()));
        }
        place
    }
}

pub(crate) struct Head {
    pub(crate) status: u16,
    pub(crate) retry_after: Option<Duration>,
    /// The Content-Type is `application/json` or `+json`.
    pub(crate) json_type: bool,
    /// The Content-Type as the server wrote it, if it is well formed and not `text/event-stream`.
    pub(crate) other_type: Option<String>,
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
/// The last argument says whether the whole body was captured: a body cut at [`ERROR_BODY_LIMIT`], or
/// by a failed read, can hold a `usage` that was not seen.
/// The fourth argument is the JSON Content-Type of the response.
pub(crate) type Classify<'a> = dyn Fn(u16, &[u8], Option<Duration>, bool, bool) -> LlmError + 'a;

/// What [`Chunks::next_before`] found.
pub(crate) enum Wait {
    Bytes(Vec<u8>),
    End,
    Timeout,
}

/// What may still be read after the end of a stream (`[DONE]`, a last error event): the first [`Tail::BYTES`] bytes after
/// the terminal event, for [`Tail::WAIT`] from the moment it came, so that a connection the server holds open does not
/// hold the turn. Comments and blank lines in it are nothing; an event is an event after the end. The count starts at
/// the byte right after the terminal event, in the parser's buffer or in what is read next, so that what is examined
/// does not depend on where the reads were cut: bytes beyond the bound are never looked at.
pub(crate) struct Tail {
    deadline: Instant,
    /// How many more bytes may be read.
    left: usize,
    /// The terminal event ended in a bare `\r` at the end of what was read: a `\n` that comes next belongs to it and
    /// is not counted.
    lf_free: bool,
}

impl Tail {
    pub(crate) const WAIT: Duration = Duration::from_secs(2);
    pub(crate) const BYTES: usize = 64 * 1024;

    /// Starts the tail right after the terminal event: what the parser already holds counts, and what lies
    /// beyond the bound is dropped from it.
    pub(crate) fn start(parser: &mut SseParser) -> Self {
        let held = parser.buffered().min(Self::BYTES);
        parser.keep_buffered(held);
        Self { deadline: Instant::now() + Self::WAIT, left: Self::BYTES - held, lf_free: parser.lf_pending() }
    }
}

/// How an HTTP error body is read: as JSON (strictly), as text, or as nothing.
pub(crate) enum ErrorBody {
    Empty,
    Json(serde_json::Value),
    /// Declared or looking like JSON and not one strict JSON object: it may hold a usage that cannot be read.
    Unreadable,
    /// A page of a gateway or proxy: no usage report in it.
    Text,
}

/// A body is JSON if its Content-Type says so, or, with no JSON type, if its first non-blank content after an
/// optional UTF-8 BOM is `{` or `[`. JSON is read strictly (a BOM, bad UTF-8, an envelope that is no object or a
/// member given twice are unreadable); the rest is text.
pub(crate) fn read_error_body(raw: &[u8], json_type: bool) -> ErrorBody {
    if raw.iter().all(u8::is_ascii_whitespace) {
        // A JSON type promises a body: none is a response that cannot be read.
        return if json_type { ErrorBody::Unreadable } else { ErrorBody::Empty };
    }
    let sniffed = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
    let looks_json =
        sniffed.iter().find(|b| !b.is_ascii_whitespace()).is_some_and(|b| matches!(b, b'{' | b'['));
    if !json_type && !looks_json {
        return ErrorBody::Text;
    }
    match crate::strict::parse(raw) {
        Ok(v) if v.is_object() => ErrorBody::Json(v),
        _ => ErrorBody::Unreadable,
    }
}

/// Decides whether a request goes out or is cancelled first: whoever claims it first, the request thread with the last
/// piece of the body or the caller's cancel. A request without the end of its body is none, so nothing can be answered
/// or billed that a cancel claimed.
#[derive(Clone, Default)]
struct Claim(Arc<AtomicBool>);

impl Claim {
    /// Whether the caller of this is the first.
    fn take(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }

    fn taken(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// The body of a request, read piece by piece once the connection stands. The read of the last piece claims the
/// request. A cancel before that ends the upload.
struct ClaimedBody<'a> {
    body: &'a [u8],
    /// `None` once the request is claimed.
    claim: Option<Claim>,
}

impl Read for ClaimedBody<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(claim) = &self.claim {
            let last = self.body.len() <= buf.len();
            if claim.taken() || (last && !claim.take()) {
                return Err(std::io::Error::other("cancelled before the whole request was sent"));
            }
            if last {
                self.claim = None;
            }
        }
        self.body.read(buf)
    }
}

pub(crate) struct Chunks {
    rx: Receiver<Item>,
    claim: Claim,
    /// See [`Call::place`].
    place: String,
    /// See [`Head::other_type`].
    other_type: Option<String>,
}

impl Chunks {
    /// Sends the request and returns the body of a successful response. An HTTP error status
    /// becomes a [`Failure`] through `classify` (status, raw body, retry-after).
    pub(crate) fn open(call: Call, cancel: &AtomicBool, classify: &Classify) -> Result<Self, Failure> {
        let mut chunks = Self::spawn(call)?;
        let head = match chunks.head(cancel) {
            Err(LlmError::Cancelled) if chunks.claim.take() => {
                return Err(Failure { error: LlmError::Cancelled, retry_after: None, unsent: true });
            }
            // The provider has the request, and what it bills for it nobody will know.
            Err(LlmError::Cancelled) => {
                return Err(LlmError::Cancelled.with_billing(Billing::unknown()).into())
            }
            head => head?,
        };
        if head.status < 300 {
            chunks.other_type = head.other_type;
            return Ok(chunks);
        }
        let mut raw = Vec::new();
        // A failed read leaves a short body; the status alone still classifies the error.
        // A cancel is not an API error, though, and the body it cut short may have held a usage: the call was
        // answered, so the bill is unknown (a cancel before the request left is the only known zero).
        let mut complete = false;
        while raw.len() < ERROR_BODY_LIMIT {
            match chunks.next(cancel) {
                Ok(Some(c)) => raw.extend_from_slice(&c),
                Ok(None) => {
                    complete = true;
                    break;
                }
                Err(LlmError::Cancelled) => {
                    return Err(LlmError::Cancelled.with_billing(Billing::unknown()).into());
                }
                Err(_) => break,
            }
        }
        // A body of exactly the limit is whole when the stream ends right after it.
        if !complete && raw.len() == ERROR_BODY_LIMIT {
            complete = matches!(chunks.next(cancel), Ok(None));
        }
        raw.truncate(ERROR_BODY_LIMIT);
        let error = classify(head.status, &raw, head.retry_after, complete, head.json_type);
        Err(Failure { error, retry_after: head.retry_after, unsent: false })
    }

    fn spawn(call: Call) -> Result<Self, LlmError> {
        // Small bound: a slow consumer pushes back on the socket instead of buffering.
        let (tx, rx) = mpsc::sync_channel(4);
        let claim = Claim::default();
        let claimed = claim.clone();
        let place = call.place();
        let to = place.clone();
        thread::Builder::new()
            .name("ader-llm-request".into())
            .spawn(move || {
                let mut req = call.agent.post(&call.url);
                for (name, value) in &call.headers {
                    req = req.header(*name, value);
                }
                // A reader has no length of its own, and without one the body would go out in chunks.
                let mut body = ClaimedBody { body: &call.body, claim: Some(claimed) };
                let req = req.header("content-length", call.body.len());
                let resp = match req.send(SendBody::from_reader(&mut body)) {
                    Ok(resp) => resp,
                    Err(e) => {
                        let _ = tx.send(Item::Head(Err(LlmError::Network(format!("{to}: {e}")))));
                        return;
                    }
                };
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after);
                let content_type = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.split(';').next().unwrap_or_default().trim().to_owned());
                let json_type = content_type
                    .as_ref()
                    .map(|t| t.to_ascii_lowercase())
                    .is_some_and(|t| t == "application/json" || t.ends_with("+json"));
                // As it was written, so that a secret in it is still recognized and masked.
                let other_type = content_type.filter(|t| {
                    let plain = |c: char| c.is_ascii_alphanumeric() || "/+-._".contains(c);
                    (1..=64).contains(&t.len())
                        && t.chars().all(plain)
                        && !t.eq_ignore_ascii_case("text/event-stream")
                });
                let head = Head { status: resp.status().as_u16(), retry_after, json_type, other_type };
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
        Ok(Self { rx, claim, place, other_type: None })
    }

    /// An answer that cannot be read as a stream and does not say it is one comes from something else than the API.
    pub(crate) fn explain(&self, e: LlmError) -> LlmError {
        match (&self.other_type, e.kind()) {
            (Some(kind), LlmError::Stream(_)) => e.redact(&|m| {
                format!(
                    "{}: the answer is {kind} and no event stream, so this is probably not the address of the API ({m})",
                    self.place
                )
            }),
            _ => e,
        }
    }

    fn broken(&self, e: &std::io::Error) -> LlmError {
        LlmError::Stream(format!("{}: read failed: {e}", self.place))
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

    /// The next piece of a stream: unbounded while the stream is going, bounded by the [`Tail`] once it has ended.
    pub(crate) fn next_bounded(
        &self,
        cancel: &AtomicBool,
        tail: &mut Option<Tail>,
    ) -> Result<Wait, LlmError> {
        let Some(t) = tail else {
            return Ok(self.next(cancel)?.map_or(Wait::End, Wait::Bytes));
        };
        if t.left == 0 {
            return Ok(Wait::Timeout);
        }
        let got = self.next_before(cancel, t.deadline)?;
        let Wait::Bytes(mut c) = got else { return Ok(got) };
        let free = usize::from(std::mem::take(&mut t.lf_free) && c.first() == Some(&b'\n'));
        c.truncate(t.left + free);
        t.left -= c.len() - free;
        Ok(Wait::Bytes(c))
    }

    /// Like [`Chunks::next`], but gives up at `deadline`.
    pub(crate) fn next_before(&self, cancel: &AtomicBool, deadline: Instant) -> Result<Wait, LlmError> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(LlmError::Cancelled);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Wait::Timeout);
            }
            match self.rx.recv_timeout(left.min(CANCEL_POLL)) {
                Ok(Item::Chunk(Ok(c))) if c.is_empty() => return Ok(Wait::End),
                Ok(Item::Chunk(Ok(c))) => return Ok(Wait::Bytes(c)),
                Ok(Item::Chunk(Err(e))) => return Err(self.broken(&e)),
                Ok(Item::Head(_)) => return Err(LlmError::Stream("a second response head".into())),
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
            Item::Chunk(Err(e)) => Err(self.broken(&e)),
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
        sink.answer_began = false;
        let result = attempt(sink);
        if !matches!(&result, Err(f) if f.unsent) {
            (sink.on_attempt)(Attempt::Sent { answer_began: sink.answer_began });
        }
        match result {
            Ok(mut r) => {
                r.earlier_attempts = earlier;
                return Ok(r);
            }
            // An attempt that was billed in an unknown amount ends the retrying: the call produced output (a
            // finish reason, say) that no event told the caller about, and the allowance cannot be enforced.
            Err(f)
                if sink.count == 0
                    && f.error.is_retryable()
                    && tries < MAX_RETRIES
                    && f.error.billing().is_none_or(|b| b.budget_tokens().is_some()) =>
            {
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
                    return Err(f.error.after(tries + 1).with_earlier(earlier));
                }
                let wait = match f.retry_after {
                    Some(d) => d.min(MAX_RETRY_WAIT),
                    None => backoff.saturating_mul(1 << tries),
                };
                tries += 1;
                let (outcome, next, of) = (f.error.code(), tries + 1, MAX_RETRIES + 1);
                (sink.on_attempt)(Attempt::Failed { outcome, billing: own, wait, next, of });
                earlier.extend(own);
                sleep(wait, cancel).map_err(|e| e.with_earlier(std::mem::take(&mut earlier)))?;
            }
            Err(f) => return Err(f.error.after(tries + 1).with_earlier(earlier)),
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
    pub(crate) on_attempt: &'a mut dyn FnMut(Attempt),
    pub(crate) count: usize,
    /// Content of an answer arrived in the current attempt, whether or not an event told of it.
    pub(crate) answer_began: bool,
}

impl Sink<'_> {
    pub(crate) fn emit(&mut self, ev: StreamEvent<'_>) {
        self.count += 1;
        (self.f)(ev);
    }
}

/// `text` with every secret (and its whitespace-trimmed form) replaced by `[redacted]`, wherever
/// it occurs and however short it is: these are the configured credentials, and a key that
/// reappears inside a longer word is still the key. Error bodies come from the server, which
/// can echo request headers back.
pub(crate) fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut forms: Vec<&str> =
        secrets.iter().flat_map(|s| [s.as_str(), s.trim()]).filter(|s| !s.is_empty()).collect();
    forms.sort_by_key(|s| std::cmp::Reverse(s.len()));
    forms.dedup();
    // Matches are found in the original text and merged where they overlap or touch: replacing one
    // occurrence first would leave a fragment of a second one that shares bytes with it.
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for s in forms {
        let mut from = 0;
        while let Some(at) = text[from..].find(s) {
            let start = from + at;
            hits.push((start, start + s.len()));
            from = start + text[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    hits.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut hits = hits.into_iter().peekable();
    while let Some((start, mut end)) = hits.next() {
        while let Some(&(next_start, next_end)) = hits.peek() {
            if next_start > end {
                break;
            }
            end = end.max(next_end);
            hits.next();
        }
        out.push_str(&text[pos..start]);
        out.push_str("[redacted]");
        pos = end;
    }
    out.push_str(&text[pos..]);
    out
}

/// The path of a base URL can be a credential, and a server can name the path of the request in an error. With its
/// slash the whole path counts, however short, unless it is no more than the likes of `/api/v1`. Without it, and for
/// each part, only what is no ordinary word: `anthropic` in a message is not the path.
pub(crate) fn path_forms(base: &str) -> Vec<String> {
    let path = base.split_once("://").and_then(|(_, rest)| rest.split_once('/')).map_or("", |(_, path)| path);
    let path = path.trim_matches('/');
    let is_word =
        |part: &str| part.len() < 8 || (part.len() < 16 && part.bytes().all(|b| b.is_ascii_lowercase()));
    let mut forms: Vec<String> =
        path.split('/').chain([path]).filter(|part| !is_word(part)).map(str::to_owned).collect();
    if path.split('/').any(|part| part.len() > 3) {
        forms.push(format!("/{path}"));
    }
    forms
}

/// The values to remove from errors for a credential as the environment held it.
pub(crate) fn secret_forms(raw: &str) -> Vec<String> {
    vec![raw.to_owned(), raw.trim().to_owned()]
}

/// Everything error text is masked with: `active` (this client's key, however short) and every
/// credential of the process, active or not. All of them go into one pass of [`redact_secrets`]: with
/// the active key alone first, a second credential that overlaps it would lose only the shared bytes
/// and keep its own suffix, which no later pass could recognise as a credential.
pub(crate) fn error_secrets(active: &[String]) -> Vec<String> {
    active.iter().cloned().chain(ader_credentials::masking_values()).collect()
}

/// What an error says of a body that was not captured whole (longer than ader reads, or the connection
/// failed while reading it): its status only. Whatever was captured can end in the middle of a secret,
/// and nothing of it is worth the risk.
pub(crate) fn cut_off_text(status: u16) -> String {
    format!("HTTP {status}: the error body could not be read to its end; its text is not shown")
}

/// The text of an error body that is not JSON: every secret removed first, then cut to 500
/// characters, so that a secret that straddles the cut is already one marker and no prefix of it
/// is left at the end.
pub(crate) fn error_text(raw: &[u8], secrets: &[String]) -> String {
    redact_secrets(&String::from_utf8_lossy(raw), secrets).chars().take(500).collect()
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

/// `scheme://host[:port]` of the URL, for `Debug` output. The path can carry a credential too.
pub(crate) fn safe_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            format!("{scheme}://{}", authority.rsplit('@').next().unwrap_or(""))
        }
        None => "<url>".to_owned(),
    }
}

/// A finish or stop reason as it may be printed and logged: only the values the providers
/// document pass. Any other text is whatever the server chose to send, so it becomes
/// `<unrecognized>`, never a part of it.
pub(crate) fn known_reason(s: &str) -> String {
    const KNOWN: [&str; 13] = [
        "stop",
        "length",
        "tool_calls",
        "function_call",
        "content_filter",
        "error",
        "end_turn",
        "tool_use",
        "max_tokens",
        "model_context_window_exceeded",
        "refusal",
        "pause_turn",
        "stop_sequence",
    ];
    if KNOWN.contains(&s) {
        s.to_owned()
    } else {
        "<unrecognized>".to_owned()
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;

    #[test]
    fn a_request_goes_out_or_is_cancelled_whichever_claims_it_first() {
        let read = |claim: &Claim| {
            let mut out = Vec::new();
            let mut body = ClaimedBody { body: b"body", claim: Some(claim.clone()) };
            body.read_to_end(&mut out).map(|_| out)
        };
        let sent = Claim::default();
        assert_eq!(read(&sent).unwrap(), b"body");
        assert!(!sent.take(), "too late for a cancel");
        let cancelled = Claim::default();
        assert!(cancelled.take());
        assert!(read(&cancelled).is_err(), "nothing goes out after the cancel");
        // Until its last piece is read the request can still be cancelled, and then the rest stays here.
        let claim = Claim::default();
        let mut body = ClaimedBody { body: b"body", claim: Some(claim.clone()) };
        let mut piece = [0; 3];
        assert_eq!(body.read(&mut piece).unwrap(), 3);
        assert!(claim.take(), "a cancel is in time");
        assert!(body.read(&mut piece).is_err());
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::*;

    fn get<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
    }

    #[test]
    fn the_proxy_comes_from_the_lookup_in_the_order_ureq_reads_it() {
        let p = proxy_from(&get(&[
            ("http_proxy", "http://low.example:1"),
            ("HTTPS_PROXY", "http://user:pass@mid.example:2"),
            ("NO_PROXY", "localhost, .internal"),
        ]))
        .unwrap();
        assert_eq!(
            (p.host(), p.port(), p.username(), p.password()),
            ("mid.example", 2, Some("user"), Some("pass"))
        );
        let p =
            proxy_from(&get(&[("HTTPS_PROXY", "http://a.example:2"), ("ALL_PROXY", "http://all.example:3")]));
        assert_eq!(p.unwrap().host(), "all.example");
        assert!(proxy_from(&get(&[("HTTP_PROXY", "not a url")])).is_none());
        assert!(proxy_from(&get(&[])).is_none());
    }
}
