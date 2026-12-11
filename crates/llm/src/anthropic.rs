//! Anthropic Messages API client (blocking, streaming).

use std::fmt;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Map, Value};
use ureq::tls::TlsConfig;

use crate::error::LlmError;
use crate::sse::SseParser;
use crate::{Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const API_VERSION: &str = "2026-10-21";
const MAX_RETRIES: u32 = 2;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);
const ERROR_BODY_LIMIT: usize = 64 * 1024;
/// Upper bound kept for a `retry-after` header (one day); far below `Duration`'s range.
const MAX_RETRY_AFTER_SECS: f64 = 86_400.0;
const MAX_CACHE_BREAKPOINTS: usize = 4;
/// How often a blocked wait looks at the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(25);

/// Credential and the header it travels in. Never printed.
#[derive(Clone)]
pub enum Auth {
    /// `x-api-key` header.
    ApiKey(String),
    /// `Authorization: Bearer` header.
    BearerToken(String),
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey(_) => f.write_str("Auth::ApiKey(<redacted>)"),
            Self::BearerToken(_) => f.write_str("Auth::BearerToken(<redacted>)"),
        }
    }
}

pub struct Anthropic {
    agent: ureq::Agent,
    url: String,
    auth: Auth,
    /// Only the real API is known to accept `eager_input_streaming`; proxies may reject it.
    eager: bool,
    backoff: Duration,
}

impl fmt::Debug for Anthropic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Anthropic").field("url", &self.url).field("auth", &self.auth).finish_non_exhaustive()
    }
}

impl Anthropic {
    /// Credentials and base URL from `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` /
    /// `ANTHROPIC_BASE_URL`.
    pub fn from_env() -> Result<Self, LlmError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, LlmError> {
        let non_empty = |k: &str| get(k).filter(|v| !v.trim().is_empty());
        let auth = match (non_empty("ANTHROPIC_API_KEY"), non_empty("ANTHROPIC_AUTH_TOKEN")) {
            (Some(key), _) => Auth::ApiKey(key),
            (None, Some(token)) => Auth::BearerToken(token),
            (None, None) => return Err(LlmError::MissingCredentials),
        };
        let base = non_empty("ANTHROPIC_BASE_URL").unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        Ok(Self::new(base, auth))
    }

    pub fn new(base_url: String, auth: Auth) -> Self {
        let base = base_url.trim_end_matches('/');
        // rustls deprecates the ring provider only for lacking post-quantum key exchange;
        // classical X25519/P-256 is what we can offer without aws-lc.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder().unversioned_rustls_crypto_provider(Arc::new(provider)).build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            // A redirect would replay our credential header to another host.
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_per_read(Some(Duration::from_secs(60)))
            .build()
            .new_agent();
        Self {
            agent,
            url: format!("{base}/v1/messages"),
            auth,
            eager: base == DEFAULT_BASE_URL,
            backoff: Duration::from_millis(500),
        }
    }

    /// Base delay for retries (doubled per attempt). `retry-after` takes precedence.
    pub fn with_retry_backoff(mut self, base: Duration) -> Self {
        self.backoff = base;
        self
    }

    fn attempt(&self, body: &[u8], cancel: &AtomicBool, sink: &mut Sink<'_>) -> Result<Response, Failure> {
        let credential = match &self.auth {
            Auth::ApiKey(k) => ("x-api-key", k.clone()),
            Auth::BearerToken(t) => ("authorization", format!("Bearer {t}")),
        };
        let call = Call {
            agent: self.agent.clone(),
            url: self.url.clone(),
            headers: vec![
                ("content-type", "application/json".to_owned()),
                ("accept", "text/event-stream".to_owned()),
                ("anthropic-version", API_VERSION.to_owned()),
                credential,
            ],
            body: body.to_vec(),
        };
        let chunks = Chunks::spawn(call)?;
        let head = chunks.head(cancel)?;
        if head.status >= 300 {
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
            return Err(Failure {
                error: http_error(head.status, &raw, head.retry_after),
                retry_after: head.retry_after,
            });
        }
        read_stream(&chunks, cancel, sink).map_err(Failure::from)
    }
}

/// A failed attempt plus the server's `retry-after` hint, which applies to 429, 529 and 5xx.
struct Failure {
    error: LlmError,
    retry_after: Option<Duration>,
}

impl From<LlmError> for Failure {
    fn from(error: LlmError) -> Self {
        Self { error, retry_after: None }
    }
}

/// Everything one HTTP request needs, owned, so that it can run on a worker thread.
struct Call {
    agent: ureq::Agent,
    url: String,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

struct Head {
    status: u16,
    retry_after: Option<Duration>,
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
struct Chunks {
    rx: Receiver<Item>,
}

impl Chunks {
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
    fn next(&self, cancel: &AtomicBool) -> Result<Option<Vec<u8>>, LlmError> {
        match self.recv(cancel)? {
            Item::Chunk(Ok(c)) if c.is_empty() => Ok(None),
            Item::Chunk(Ok(c)) => Ok(Some(c)),
            Item::Chunk(Err(e)) => Err(LlmError::Stream(format!("read failed: {e}"))),
            Item::Head(_) => Err(LlmError::Stream("a second response head".into())),
        }
    }
}

impl Provider for Anthropic {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        validate(req)?;
        let body = serde_json::to_vec(&build_body(req, self.eager))
            .map_err(|e| LlmError::InvalidRequest(e.to_string()))?;
        let mut sink = Sink { f: on_event, count: 0 };
        let mut attempt = 0;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(LlmError::Cancelled);
            }
            match self.attempt(&body, cancel, &mut sink) {
                Ok(r) => return Ok(r),
                // Once the caller has seen output, a retry would duplicate it.
                Err(f) if sink.count == 0 && f.error.is_retryable() && attempt < MAX_RETRIES => {
                    let wait = match f.retry_after {
                        Some(d) => d.min(MAX_RETRY_WAIT),
                        None => self.backoff.saturating_mul(1 << attempt),
                    };
                    attempt += 1;
                    sleep(wait, cancel)?;
                }
                Err(f) => return Err(f.error),
            }
        }
    }
}

/// Rejects what the API would answer with a 400, before spending a round trip on it.
fn validate(req: &Request) -> Result<(), LlmError> {
    let mut breakpoints = req.system.iter().filter(|s| s.cache).count();
    for (i, m) in req.messages.iter().enumerate() {
        match m {
            Message::User { text, cache } => {
                if text.trim().is_empty() {
                    return Err(LlmError::InvalidRequest(format!("messages[{i}]: user text is empty")));
                }
                breakpoints += usize::from(*cache);
            }
            Message::ToolResult { cache, .. } => breakpoints += usize::from(*cache),
            Message::Assistant { .. } => {}
        }
    }
    if breakpoints > MAX_CACHE_BREAKPOINTS {
        return Err(LlmError::InvalidRequest(format!(
            "{breakpoints} cache breakpoints in the request; the API allows at most {MAX_CACHE_BREAKPOINTS}"
        )));
    }
    Ok(())
}

fn sleep(total: Duration, cancel: &AtomicBool) -> Result<(), LlmError> {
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

fn parse_retry_after(v: &str) -> Option<Duration> {
    // Only the delta-seconds form; an HTTP-date falls back to our own backoff.
    let secs: f64 = v.trim().parse().ok()?;
    // Clamp before converting: `from_secs_f64` panics beyond Duration's range.
    (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs.min(MAX_RETRY_AFTER_SECS)))
}

fn http_error(status: u16, raw: &[u8], retry_after: Option<Duration>) -> LlmError {
    let parsed: Option<Value> = serde_json::from_slice(raw).ok();
    let err = parsed.as_ref().and_then(|v| v.get("error"));
    let field = |name: &str| err.and_then(|e| e.get(name)).and_then(Value::as_str);
    let kind = field("type").unwrap_or("unknown");
    let code = err.and_then(|e| e.pointer("/details/error_code")).and_then(Value::as_str);
    let message = match field("message") {
        Some(m) => m.to_owned(),
        None if raw.is_empty() => format!("HTTP {status}"),
        None => String::from_utf8_lossy(raw).chars().take(500).collect(),
    };
    LlmError::from_api(status, kind, code, message, retry_after)
}

/// Counts events handed to the caller so retries know whether output was already seen.
struct Sink<'a> {
    f: &'a mut dyn FnMut(StreamEvent<'_>),
    count: usize,
}

impl Sink<'_> {
    fn emit(&mut self, ev: StreamEvent<'_>) {
        self.count += 1;
        (self.f)(ev);
    }
}

fn read_stream(chunks: &Chunks, cancel: &AtomicBool, sink: &mut Sink<'_>) -> Result<Response, LlmError> {
    let mut parser = SseParser::default();
    let mut acc = Accumulator::default();
    loop {
        let chunk = match chunks.next(cancel) {
            Ok(Some(c)) => c,
            Ok(None) => {
                return Err(acc.fail(LlmError::Stream("connection closed before message_stop".into())))
            }
            Err(e) => return Err(acc.fail(e)),
        };
        parser.push(&chunk).map_err(|m| acc.fail(LlmError::Stream(m)))?;
        loop {
            let data = match parser.next_event() {
                Ok(Some(d)) => d,
                Ok(None) => break,
                Err(m) => return Err(acc.fail(LlmError::Stream(m))),
            };
            if cancel.load(Ordering::Relaxed) {
                return Err(acc.fail(LlmError::Cancelled));
            }
            match acc.handle(&data, sink) {
                Ok(true) => return acc.finish(),
                Ok(false) => {}
                Err(e) => return Err(acc.fail(e)),
            }
        }
    }
}

/// Builds the response from stream events. Content blocks are kept as raw JSON.
#[derive(Default)]
struct Accumulator {
    id: String,
    model: String,
    blocks: Vec<Value>,
    /// Open tool_use block: (block index, partial JSON so far). The API sends blocks one
    /// after another; anything else is reported as a stream error rather than guessed at.
    open_tool: Option<(usize, String)>,
    /// Completed tool_use blocks whose input was unusable: (block index, reason and raw text).
    invalid: Vec<(usize, String)>,
    stop_reason: Option<String>,
    usage: Usage,
    /// `message_start` seen: from here on errors carry the usage.
    started: bool,
}

impl Accumulator {
    /// Attach the usage seen so far to an error, once the message has started.
    fn fail(&self, e: LlmError) -> LlmError {
        if self.started {
            e.with_usage(self.usage)
        } else {
            e
        }
    }

    /// Returns `true` at `message_stop`.
    fn handle(&mut self, data: &str, sink: &mut Sink<'_>) -> Result<bool, LlmError> {
        let ev: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Stream(format!("invalid event JSON: {e}")))?;
        let index = ev.get("index").and_then(Value::as_u64).and_then(|i| usize::try_from(i).ok());
        match ev.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                self.started = true;
                let msg = ev.get("message");
                let s = |k: &str| {
                    msg.and_then(|m| m.get(k)).and_then(Value::as_str).unwrap_or_default().to_owned()
                };
                self.id = s("id");
                self.model = s("model");
                if let Some(u) = msg.and_then(|m| m.get("usage")) {
                    merge_usage(&mut self.usage, u);
                }
            }
            Some("content_block_start") => {
                let block = ev
                    .get("content_block")
                    .cloned()
                    .ok_or_else(|| LlmError::Stream("content_block_start without block".into()))?;
                if self.open_tool.is_some() {
                    return Err(LlmError::Stream(
                        "content block start while a tool_use block is open".into(),
                    ));
                }
                if index != Some(self.blocks.len()) {
                    return Err(LlmError::Stream("unexpected content block index".into()));
                }
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let name = block.get("name").and_then(Value::as_str).unwrap_or_default();
                    sink.emit(StreamEvent::ToolUseStart { name });
                    self.open_tool = Some((self.blocks.len(), String::new()));
                }
                self.blocks.push(block);
            }
            Some("content_block_delta") => self.delta(&ev, index, sink)?,
            Some("content_block_stop") => self.close_block(index)?,
            Some("message_delta") => {
                if let Some(r) = ev.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(r.to_owned());
                }
                if let Some(u) = ev.get("usage") {
                    merge_usage(&mut self.usage, u);
                }
                if self.stop_reason.as_deref() == Some("max_tokens") && self.open_tool.is_some() {
                    return Err(LlmError::ToolInput(
                        "max_tokens reached while the tool input was still open".into(),
                    ));
                }
            }
            Some("message_stop") => return Ok(true),
            Some("error") => return Err(self.stream_error(&ev, sink)),
            // `ping` and event types added later.
            _ => {}
        }
        Ok(false)
    }

    fn delta(&mut self, ev: &Value, index: Option<usize>, sink: &mut Sink<'_>) -> Result<(), LlmError> {
        let block = index
            .and_then(|i| self.blocks.get_mut(i))
            .ok_or_else(|| LlmError::Stream("delta for unknown content block".into()))?;
        let delta = ev.get("delta");
        let str_field = |k: &str| delta.and_then(|d| d.get(k)).and_then(Value::as_str);
        match delta.and_then(|d| d.get("type")).and_then(Value::as_str) {
            Some("text_delta") => {
                if let Some(t) = str_field("text") {
                    append(block, "text", t);
                    sink.emit(StreamEvent::TextDelta(t));
                }
            }
            Some("input_json_delta") => {
                let Some((_, partial)) = self.open_tool.as_mut().filter(|(open, _)| Some(*open) == index)
                else {
                    let msg = "input_json_delta for a block that is not the open tool_use";
                    return Err(LlmError::Stream(msg.into()));
                };
                if let Some(p) = str_field("partial_json") {
                    partial.push_str(p);
                    sink.emit(StreamEvent::ToolInputDelta(p));
                }
            }
            Some("thinking_delta") => {
                if let Some(t) = str_field("thinking") {
                    append(block, "thinking", t);
                }
            }
            Some("signature_delta") => {
                if let (Some(sig), Some(obj)) = (str_field("signature"), block.as_object_mut()) {
                    obj.insert("signature".into(), Value::String(sig.to_owned()));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn close_block(&mut self, index: Option<usize>) -> Result<(), LlmError> {
        if index.is_none_or(|i| i >= self.blocks.len()) {
            return Err(LlmError::Stream("content_block_stop for an unknown content block".into()));
        }
        if self.open_tool.as_ref().map(|(open, _)| *open) != index {
            return Ok(());
        }
        let Some((open, partial)) = self.open_tool.take() else {
            return Ok(());
        };
        let parsed: Result<Value, String> = if partial.trim().is_empty() {
            Ok(Value::Object(Map::new()))
        } else {
            match serde_json::from_str::<Value>(&partial) {
                Ok(v) if v.is_object() => Ok(v),
                Ok(_) => Err("tool input is not a JSON object".into()),
                Err(e) => Err(format!("tool input is not valid JSON: {e}")),
            }
        };
        let input = parsed.unwrap_or_else(|reason| {
            self.invalid.push((open, format!("{reason}; raw input: {partial}")));
            // The block is replayed in the next request, so it needs a syntactically valid input.
            Value::Object(Map::new())
        });
        if let Some(obj) = self.blocks.get_mut(open).and_then(Value::as_object_mut) {
            obj.insert("input".into(), input);
        }
        Ok(())
    }

    /// Before any output the error may be transient and retryable, so classify it like an
    /// HTTP error; afterwards it is a plain stream failure.
    fn stream_error(&self, ev: &Value, sink: &Sink<'_>) -> LlmError {
        let field = |k: &str| ev.pointer(&format!("/error/{k}")).and_then(Value::as_str);
        let kind = field("type").unwrap_or("unknown");
        let message = field("message").unwrap_or("no message").to_owned();
        if sink.count == 0 {
            LlmError::from_api(0, kind, field("details/error_code"), message, None)
        } else {
            LlmError::Stream(format!("{kind}: {message}"))
        }
    }

    fn finish(mut self) -> Result<Response, LlmError> {
        self.build().map_err(|e| self.fail(e))
    }

    fn build(&mut self) -> Result<Response, LlmError> {
        let refused = self.stop_reason.as_deref() == Some("refusal");
        if self.open_tool.take().is_some() && !refused {
            return Err(LlmError::Stream("message ended inside a tool input".into()));
        }
        if refused {
            // A refusal can cut a tool call off mid-input, and the partial output is to be
            // discarded; an unpaired tool_use could not be answered anyway.
            self.blocks.retain(|b| b.get("type").and_then(Value::as_str) != Some("tool_use"));
        }
        let stop_reason = match self.stop_reason.as_deref() {
            None => return Err(LlmError::Stream("message ended without stop_reason".into())),
            Some("end_turn") => StopReason::EndTurn,
            Some("tool_use") => StopReason::ToolUse,
            Some("max_tokens") => StopReason::MaxTokens,
            Some("refusal") => StopReason::Refusal,
            Some("pause_turn") => StopReason::PauseTurn,
            Some(other) => StopReason::Other(other.to_owned()),
        };
        let mut text = String::new();
        let mut tool_uses = Vec::new();
        for (i, b) in self.blocks.iter().enumerate() {
            let s = |k: &str| b.get(k).and_then(Value::as_str).map(str::to_owned);
            match b.get("type").and_then(Value::as_str) {
                Some("text") => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or("")),
                Some("tool_use") => tool_uses.push(ToolUse {
                    id: s("id").unwrap_or_default(),
                    name: s("name").unwrap_or_default(),
                    input: b.get("input").cloned().unwrap_or(Value::Null),
                    invalid: self.invalid.iter().find(|(at, _)| *at == i).map(|(_, why)| why.clone()),
                }),
                _ => {}
            }
        }
        // Truncation can still yield valid-looking JSON, so a cut-off turn never yields tools.
        if stop_reason == StopReason::MaxTokens && !tool_uses.is_empty() {
            return Err(LlmError::ToolInput(
                "max_tokens reached in a turn with a tool call; its input may be truncated".into(),
            ));
        }
        Ok(Response {
            id: std::mem::take(&mut self.id),
            model: std::mem::take(&mut self.model),
            blocks: std::mem::take(&mut self.blocks),
            text,
            tool_uses,
            stop_reason,
            usage: self.usage,
        })
    }
}

fn append(block: &mut Value, key: &str, extra: &str) {
    if let Some(Value::String(s)) = block.get_mut(key) {
        s.push_str(extra);
    }
}

/// Later values win; fields absent from an event keep their earlier value.
fn merge_usage(usage: &mut Usage, u: &Value) {
    let set = |key: &str, slot: &mut u64| {
        if let Some(n) = u.get(key).and_then(Value::as_u64) {
            *slot = n;
        }
    };
    set("input_tokens", &mut usage.input);
    set("output_tokens", &mut usage.output);
    set("cache_read_input_tokens", &mut usage.cache_read);
    set("cache_creation_input_tokens", &mut usage.cache_write);
}

fn cache_control() -> Value {
    json!({"type": "ephemeral"})
}

fn with_cache(mut block: Value, cache: bool) -> Value {
    if cache {
        block["cache_control"] = cache_control();
    }
    block
}

/// Request JSON. Deliberately absent: `temperature`/`top_p`/`top_k` (rejected by these
/// models), `thinking` (adaptive by default) and `tool_choice` (auto by default).
pub(crate) fn build_body(req: &Request, eager: bool) -> Value {
    let mut tool = json!({
        "name": req.tool.name,
        "description": req.tool.description,
        "input_schema": req.tool.input_schema,
    });
    if eager {
        tool["eager_input_streaming"] = Value::Bool(true);
    }

    // Parallel tool calls need all their results in one user message, so consecutive
    // user-side items are merged.
    let mut messages: Vec<Value> = Vec::new();
    let mut user_blocks: Vec<Value> = Vec::new();
    let flush = |messages: &mut Vec<Value>, blocks: &mut Vec<Value>| {
        if !blocks.is_empty() {
            messages.push(json!({"role": "user", "content": std::mem::take(blocks)}));
        }
    };
    for m in &req.messages {
        match m {
            Message::User { text, cache } => {
                user_blocks.push(with_cache(json!({"type": "text", "text": text}), *cache));
            }
            Message::ToolResult { tool_use_id, content, is_error, cache } => {
                let mut b = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": content,
                });
                if *is_error {
                    b["is_error"] = Value::Bool(true);
                }
                user_blocks.push(with_cache(b, *cache));
            }
            Message::Assistant { blocks } => {
                flush(&mut messages, &mut user_blocks);
                messages.push(json!({"role": "assistant", "content": blocks}));
            }
        }
    }
    flush(&mut messages, &mut user_blocks);

    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "stream": true,
        "tools": [tool],
        "messages": messages,
    });
    if !req.system.is_empty() {
        body["system"] =
            req.system.iter().map(|s| with_cache(json!({"type": "text", "text": s.text}), s.cache)).collect();
    }
    if let Some(effort) = &req.effort {
        body["output_config"] = json!({"effort": effort});
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
    }

    #[test]
    fn retry_after_never_panics() {
        for v in ["1e20", "1e300", "1.7e308"] {
            let d = parse_retry_after(v).unwrap();
            assert_eq!(d, Duration::from_secs_f64(MAX_RETRY_AFTER_SECS), "{v}");
        }
        for v in ["inf", "nan", "-1", "abc", "", "Wed, 21 Oct 2026 07:28:00 GMT"] {
            assert_eq!(parse_retry_after(v), None, "{v}");
        }
        assert_eq!(parse_retry_after(" 1.5 "), Some(Duration::from_millis(1500)));
    }

    #[test]
    fn missing_credentials() {
        assert_eq!(Anthropic::from_lookup(env(&[])).unwrap_err(), LlmError::MissingCredentials);
        assert_eq!(
            Anthropic::from_lookup(env(&[("ANTHROPIC_API_KEY", "  ")])).unwrap_err(),
            LlmError::MissingCredentials
        );
    }

    #[test]
    fn api_key_wins_over_token_and_base_url_overrides() {
        let c = Anthropic::from_lookup(env(&[
            ("ANTHROPIC_API_KEY", "k"),
            ("ANTHROPIC_AUTH_TOKEN", "t"),
            ("ANTHROPIC_BASE_URL", "http://proxy.local/"),
        ]))
        .unwrap();
        assert!(matches!(c.auth, Auth::ApiKey(ref k) if k == "k"));
        assert_eq!(c.url, "http://proxy.local/v1/messages");
        assert!(!c.eager);

        let c = Anthropic::from_lookup(env(&[("ANTHROPIC_AUTH_TOKEN", "t")])).unwrap();
        assert!(matches!(c.auth, Auth::BearerToken(ref t) if t == "t"));
        assert_eq!(c.url, "https://api.anthropic.com/v1/messages");
        assert!(c.eager);
    }

    #[test]
    fn eager_input_streaming_only_when_requested() {
        let req = Request {
            model: "claude-haiku-5-5".into(),
            system: vec![],
            tool: crate::Tool {
                name: "codemode".into(),
                description: "d".into(),
                input_schema: json!({"type": "object"}),
            },
            messages: vec![],
            max_tokens: 10,
            effort: None,
        };
        assert_eq!(build_body(&req, true)["tools"][0]["eager_input_streaming"], true);
        assert!(build_body(&req, false)["tools"][0].get("eager_input_streaming").is_none());
    }
}
