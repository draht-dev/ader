//! Anthropic Messages API client (blocking, streaming).

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::error::LlmError;
use crate::http::{
    checked_base, cut_off_text, error_secrets, error_text, known_reason, new_agent, path_forms,
    read_error_body, redact_secrets, safe_url, secret_forms, with_retries, Call, Chunks, ErrorBody, Failure,
    Sink, Tail, Wait,
};
#[cfg(test)]
use crate::http::{parse_retry_after, MAX_RETRY_AFTER_SECS};
use crate::sse::SseParser;
use crate::strict;
use crate::{
    Attempt, Billing, CacheTtl, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse,
    Usage, UsageKnown,
};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const API_VERSION: &str = "2026-10-21";
const MAX_CACHE_BREAKPOINTS: usize = 4;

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
    /// Why every request is refused: a key the redactor could not mask. Checked here and not only
    /// in `from_env`, so that no constructor yields a client that writes an unmasked key.
    refused: Option<String>,
}

impl fmt::Debug for Anthropic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Anthropic")
            .field("url", &safe_url(&self.url))
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

impl Anthropic {
    /// Credentials and base URL from `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` /
    /// `ANTHROPIC_BASE_URL`.
    pub fn from_env() -> Result<Self, LlmError> {
        Self::from_lookup(ader_credentials::var)
    }

    pub(crate) fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, LlmError> {
        ader_credentials::check_lengths(&get).map_err(LlmError::Setup)?;
        let non_empty = |k: &str| get(k).filter(|v| !v.trim().is_empty());
        let auth = match (non_empty("ANTHROPIC_API_KEY"), non_empty("ANTHROPIC_AUTH_TOKEN")) {
            (Some(key), _) => Auth::ApiKey(key),
            (None, Some(token)) => Auth::BearerToken(token),
            (None, None) => return Err(LlmError::MissingCredentials),
        };
        let base = non_empty("ANTHROPIC_BASE_URL").unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        let base = checked_base("ANTHROPIC_BASE_URL", base.trim())?;
        Ok(Self::new(base, auth))
    }

    pub fn new(base_url: String, auth: Auth) -> Self {
        Self::with_agent(base_url, auth, new_agent(true))
    }

    /// Connect directly to a local server without consulting the configured proxy.
    pub fn new_without_proxy(base_url: String, auth: Auth) -> Self {
        Self::with_agent(base_url, auth, new_agent(false))
    }

    fn with_agent(base_url: String, auth: Auth, agent: ureq::Agent) -> Self {
        let base = base_url.trim_end_matches('/');
        let (Auth::ApiKey(key) | Auth::BearerToken(key)) = &auth;
        Self {
            agent,
            url: format!("{base}/v1/messages"),
            refused: ader_credentials::check_key("the Anthropic credential", key).err(),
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

    fn secrets(&self) -> Vec<String> {
        match &self.auth {
            Auth::ApiKey(k) | Auth::BearerToken(k) => error_secrets(
                &[secret_forms(k), path_forms(self.url.trim_end_matches("/v1/messages"))].concat(),
            ),
        }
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
            provider: "anthropic",
            // `eager` says that the base URL is Anthropic's own.
            base_var: (!self.eager).then_some("ANTHROPIC_BASE_URL"),
        };
        let secrets = self.secrets();
        let chunks = Chunks::open(call, cancel, &|status, raw, retry_after, complete, json_type| {
            http_error(status, raw, retry_after, complete, json_type, &secrets)
        })?;
        read_stream(&chunks, cancel, sink).map_err(|e| chunks.explain(e).into())
    }
}

impl Provider for Anthropic {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        self.send_reporting(req, cancel, on_event, &mut |_| {})
    }

    fn send_reporting(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
        on_attempt: &mut dyn FnMut(Attempt),
    ) -> Result<Response, LlmError> {
        if let Some(why) = &self.refused {
            return Err(LlmError::Setup(why.clone()));
        }
        validate(req)?;
        let body = serde_json::to_vec(&build_body(req, self.eager))
            .map_err(|e| LlmError::InvalidRequest(e.to_string()))?;
        let mut sink = Sink { f: on_event, on_attempt, count: 0, answer_began: false };
        let secrets = self.secrets();
        with_retries(self.backoff, cancel, &mut sink, req.token_allowance, |sink| {
            self.attempt(&body, cancel, sink)
        })
        .map_err(|e| {
            let key = match &self.auth {
                Auth::ApiKey(_) => "ANTHROPIC_API_KEY",
                Auth::BearerToken(_) => "ANTHROPIC_AUTH_TOKEN",
            };
            e.redact(&|text| redact_secrets(text, &secrets)).with_advice(key, true, &req.model)
        })
    }

    /// One-hour cache writes cost twice the input price, 5-minute ones 1.25 times. A write count with no split by
    /// lifetime (only the flat count was reported) is priced at the 1-hour rate: an upper bound, never an undercount.
    ///
    /// A cost the server reports (an Anthropic-compatible router such as OpenRouter) is the price of a model the table
    /// does not know; where the table has one, the larger of the two is booked.
    fn price_billing(&self, model: &str, billing: &Billing) -> Option<f64> {
        let table = crate::cost_usd_by_lifetime(model, &billing.usage, billing.cache_write_5m);
        match (billing.reported_cost_usd, table) {
            // A field of the response never lowers the bill below the table price.
            (Some(reported), Some(table)) => Some(reported.max(table)),
            (reported, table) => reported.or(table),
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

/// The server can echo the request headers in an error body, so the credential is removed before
/// the text is cut to its length limit (a cut could leave all but a few characters of a key).
fn http_error(
    status: u16,
    raw: &[u8],
    retry_after: Option<Duration>,
    complete: bool,
    json_type: bool,
    secrets: &[String],
) -> LlmError {
    // The usage may be in the part that was not read: the call may have been billed, in an unknown
    // amount, and is not repeated.
    if !complete {
        return LlmError::from_api(status, "unknown", None, cut_off_text(status), retry_after)
            .with_billing(Billing::unknown());
    }
    // JSON is read strictly (a BOM, a member twice, a number out of range, bad UTF-8, an array: unreadable, and what it
    // holds may be a usage, so its bill is unknown). Text from a gateway or proxy carries no usage report: a known zero
    // that is quoted and can be retried.
    let (parsed, unreadable) = match read_error_body(raw, json_type) {
        ErrorBody::Json(v) => (Some(v), false),
        ErrorBody::Unreadable => (None, true),
        ErrorBody::Empty | ErrorBody::Text => (None, false),
    };
    let err = parsed.as_ref().and_then(|v| v.get("error"));
    let field = |name: &str| err.and_then(|e| e.get(name)).and_then(Value::as_str);
    let kind = field("type").unwrap_or("unknown");
    let code = err.and_then(|e| e.pointer("/details/error_code")).and_then(Value::as_str);
    let message = match field("message") {
        Some(m) => redact_secrets(m, secrets),
        None if raw.is_empty() => format!("HTTP {status}"),
        None => error_text(raw, secrets),
    };
    let error = LlmError::from_api(status, kind, code, message, retry_after);
    if unreadable {
        return error.with_billing(Billing::unknown());
    }
    // A failed attempt can have been billed; the budget needs to know before the retry decision.
    let mut counts = Counts::default();
    for u in parsed.iter().flat_map(event_usages) {
        counts.merge(u);
    }
    if parsed
        .iter()
        .flat_map(|v| [v.get("usage"), v.pointer("/message/usage"), v.pointer("/error/usage")])
        .flatten()
        .any(usage_malformed)
        || counts.contradicts()
    {
        return error.with_billing(Billing::unknown());
    }
    if counts.is_empty() {
        return error;
    }
    error.with_billing(counts.billing())
}

fn read_stream(chunks: &Chunks, cancel: &AtomicBool, sink: &mut Sink<'_>) -> Result<Response, LlmError> {
    let mut parser = SseParser::default();
    let mut acc = Accumulator::default();
    // Set when `message_stop` or an `error` event came: the rest is read through the same parser, but only within the
    // tail's bound.
    let mut tail: Option<Tail> = None;
    loop {
        let chunk = match chunks.next_bounded(cancel, &mut tail) {
            Ok(Wait::Bytes(c)) => c,
            Ok(Wait::End | Wait::Timeout) => return acc.end_of_stream(parser.unfinished()),
            // A transport error at any point: the rest of the stream, usage included, was never seen.
            Err(e) => return Err(acc.fail(e, false)),
        };
        parser.push(&chunk);
        loop {
            let data = match parser.next_event() {
                Ok(Some(d)) => d,
                Ok(None) => break,
                Err(m) => {
                    acc.malformed = true;
                    return Err(acc.fail(LlmError::Stream(m), false));
                }
            };
            if cancel.load(Ordering::Relaxed) {
                return Err(acc.fail(LlmError::Cancelled, false));
            }
            let name = parser.event_name().map(str::to_owned);
            if let Err(e) = acc.handle(&data, name.as_deref(), sink) {
                return Err(acc.fail(e, false));
            }
            // The message ends at `message_stop`, and so does an error event: the rest of the body is read through the
            // same parser, within the tail's bound.
            if tail.is_none() && (acc.error_event.is_some() || acc.stopped) {
                tail = Some(Tail::start(&mut parser));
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
    /// An `input_json_delta` came for the open tool_use block (an empty one counts: its text is then no `{}`).
    delta_seen: bool,
    /// Blocks that were stopped: a second stop for one is malformed.
    closed: Vec<usize>,
    /// Completed tool_use blocks whose input was unusable: (block index, reason and raw text).
    invalid: Vec<(usize, String)>,
    stop_reason: Option<String>,
    counts: Counts,
    /// `message_start` seen: from here on errors carry the usage.
    started: bool,
    /// An event that is not strict JSON, or a usage that cannot be taken as it is: what the call billed is unknown.
    malformed: bool,
    /// The first thing that makes the turn unusable without making the stream unreadable (a call that cannot be
    /// placed): the stream is read to `message_stop` first, then the turn fails with the bill.
    conflict: Option<LlmError>,
    /// An `error` event, kept until the stream ends: it is the end of the stream only if it is the last event.
    error_event: Option<LlmError>,
    /// `message_stop` came: nothing may follow it.
    stopped: bool,
}

impl Accumulator {
    /// What the call billed so far, with the fields the server never reported marked unknown.
    fn billing(&self) -> Billing {
        self.counts.billing()
    }

    fn contradicts(&self) -> bool {
        self.counts.contradicts()
    }

    /// What a failed call billed, decided in this one place (Rule C). The bill is known only if the stream ended
    /// cleanly (`message_stop`, or an `error` event that is the last event, with nothing cut off) and every usage
    /// it carried is valid; then it is the merged usage. A stream that was not clean, or holds anything malformed,
    /// is an unknown bill as soon as the server showed anything at all.
    fn fail(&self, e: LlmError, clean: bool) -> LlmError {
        if !clean || self.malformed || self.contradicts() {
            // The request was sent and the answer began (HTTP 200): what is missing may have held the usage.
            return e.with_billing(Billing::unknown());
        }
        if self.started || !self.counts.is_empty() {
            e.with_billing(self.billing())
        } else {
            e
        }
    }

    /// The body ended without `message_stop`.
    fn end_of_stream(mut self, cut_off: bool) -> Result<Response, LlmError> {
        if cut_off {
            self.malformed = true;
            return Err(self.fail(LlmError::Stream("the stream ended inside an event".into()), false));
        }
        if let Some(e) = self.error_event.take() {
            return Err(self.fail(e, true));
        }
        if self.stopped {
            return self.finish();
        }
        Err(self.fail(LlmError::Stream("connection closed before message_stop".into()), false))
    }

    /// Something in the stream cannot be read as it is.
    fn bad(&mut self, what: &str) -> LlmError {
        self.malformed = true;
        LlmError::Stream(format!("malformed event: {what}"))
    }

    /// The turn cannot be used, but the stream can be read on: the first reason is kept.
    fn refuse(&mut self, what: &str) {
        self.conflict.get_or_insert_with(|| LlmError::Stream(what.to_owned()));
    }

    /// `name` is the `event:` line of the event, when it had one.
    fn handle(&mut self, data: &str, name: Option<&str>, sink: &mut Sink<'_>) -> Result<(), LlmError> {
        if self.error_event.is_some() {
            return Err(self.bad("an event after an error event"));
        }
        if self.stopped {
            return Err(self.bad("an event after message_stop"));
        }
        let ev: Value = match strict::parse_str(data) {
            Ok(v) if v.is_object() => v,
            Ok(_) => return Err(self.bad("an event that is not a JSON object")),
            Err(e) => return Err(self.bad(&format!("invalid event JSON: {e}"))),
        };
        // The type says what the event is: with none, it could be any of them (a delta of a tool's input, say).
        let Some(kind) = ev.get("type").and_then(Value::as_str) else {
            return Err(self.bad("an event with no string type"));
        };
        // The name and the type are two statements about one event: where they differ, which is it?
        if name.is_some_and(|n| n != kind) {
            return Err(self.bad("an event whose name is not its type"));
        }
        // The message starts the stream (an error can still come first, and is the API's answer).
        if !self.started && !matches!(kind, "message_start" | "error") {
            return Err(self.bad("an event before message_start"));
        }
        // Every place a usage can be, on any event (`message_start` and `message_stop` carry one at the top and
        // inside `message`): all of it is checked, and all of it counts, the larger figure of each field.
        let usages: Vec<&Value> = [ev.get("usage"), ev.pointer("/message/usage"), ev.pointer("/error/usage")]
            .into_iter()
            .flatten()
            .collect();
        if usages.iter().any(|u| usage_malformed(u)) {
            return Err(self.bad("a usage that cannot be taken as it is"));
        }
        for u in usages {
            self.counts.merge(u);
        }
        let index = match ev.get("index") {
            None => None,
            Some(i) => match i.as_u64().and_then(|i| usize::try_from(i).ok()) {
                Some(i) => Some(i),
                None => return Err(self.bad("a block index that is not a whole number")),
            },
        };
        match kind {
            "message_start" => {
                // Two messages in one stream: what they carry cannot be told apart.
                if self.started {
                    return Err(self.bad("a second message_start"));
                }
                // A message that has stopped is not one that is starting.
                if ev.pointer("/message/stop_reason").is_some_and(|r| !r.is_null()) {
                    return Err(self.bad("a message_start with a stop_reason"));
                }
                // A message starts empty: content that came with it is output that cannot be told from the blocks.
                if ev
                    .pointer("/message/content")
                    .is_some_and(|c| !c.is_null() && !c.as_array().is_some_and(Vec::is_empty))
                {
                    return Err(self.bad("a message_start that already has content"));
                }
                self.started = true;
                let msg = ev.get("message");
                let s = |k: &str| {
                    msg.and_then(|m| m.get(k)).and_then(Value::as_str).unwrap_or_default().to_owned()
                };
                self.id = s("id");
                self.model = s("model");
            }
            "content_block_start" => {
                sink.answer_began = true;
                let Some(block) = ev.get("content_block").cloned() else {
                    return Err(self.bad("content_block_start without block"));
                };
                if self.open_tool.is_some() {
                    return Err(self.bad("a content block starts while a tool_use block is open"));
                }
                if index != Some(self.blocks.len()) {
                    return Err(self.bad("a content block index that is out of order or used twice"));
                }
                // The deltas append to the text of the block: one that is not a string would drop them.
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    let Some(text) = block.get("text").and_then(Value::as_str) else {
                        return Err(self.bad("a text block whose text is not a string"));
                    };
                    // Claude starts with an empty text, but other servers that speak this API may not.
                    if !text.is_empty() {
                        sink.emit(StreamEvent::TextDelta(text));
                    }
                }
                if block.get("type").and_then(Value::as_str) == Some("thinking")
                    && !block.get("thinking").is_some_and(Value::is_string)
                {
                    return Err(self.bad("a thinking block whose thinking is not a string"));
                }
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let Some(id) = block.get("id").and_then(Value::as_str) else {
                        return Err(self.bad("a tool_use block whose id is not a string"));
                    };
                    if block.get("input").is_some_and(|i| !i.is_object()) {
                        return Err(self.bad("a tool_use block whose input is not an object"));
                    }
                    // A call after the message was complete (a stop reason came), or one that reuses an id,
                    // cannot be placed with certainty: nothing runs.
                    if self.stop_reason.is_some() {
                        self.refuse("a tool_use block after the end of the message was announced");
                    }
                    if self.blocks.iter().any(|b| {
                        b.get("type").and_then(Value::as_str) == Some("tool_use")
                            && b.get("id").and_then(Value::as_str) == Some(id)
                    }) {
                        self.refuse("two tool_use blocks have the same id");
                    }
                    let Some(name) = block.get("name").and_then(Value::as_str) else {
                        return Err(self.bad("a tool_use block whose name is not a string"));
                    };
                    sink.emit(StreamEvent::ToolUseStart { name });
                    self.open_tool = Some((self.blocks.len(), String::new()));
                    self.delta_seen = false;
                }
                self.blocks.push(block);
            }
            "content_block_delta" => self.delta(&ev, index, sink)?,
            "content_block_stop" => self.close_block(index)?,
            "message_delta" => {
                match ev.pointer("/delta/stop_reason") {
                    None | Some(Value::Null) | Some(Value::String(_)) => {}
                    Some(_) => return Err(self.bad("a stop reason that is not a string")),
                }
                if let Some(r) = ev.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    sink.answer_began = true;
                    match &self.stop_reason {
                        Some(first) if first != r => self.refuse("two different stop reasons in one message"),
                        _ => self.stop_reason = Some(r.to_owned()),
                    }
                }
            }
            "message_stop" => self.stopped = true,
            "error" => self.error_event = Some(self.stream_error(&ev, sink)),
            "ping" => {}
            // Event types added later are skipped, but not while a tool's input is open: the event could be a
            // part of it.
            _ if self.open_tool.is_none() => {}
            _ => return Err(self.bad("an event of an unknown type while a tool_use block is open")),
        }
        Ok(())
    }

    fn delta(&mut self, ev: &Value, index: Option<usize>, sink: &mut Sink<'_>) -> Result<(), LlmError> {
        let Some(block) = index.and_then(|i| self.blocks.get_mut(i)) else {
            return Err(self.bad("a delta for an unknown content block"));
        };
        let delta = ev.get("delta");
        let str_field = |k: &str| delta.and_then(|d| d.get(k)).and_then(Value::as_str);
        let kind = delta.and_then(|d| d.get("type")).and_then(Value::as_str);
        // A tool block takes input deltas and nothing else, and only while it is open. While one is open, a delta
        // that cannot be read (no type, one that is no string, one this client does not know) could be its input.
        let tool_block = block.get("type").and_then(Value::as_str) == Some("tool_use");
        let known = matches!(
            kind,
            Some(
                "text_delta"
                    | "input_json_delta"
                    | "thinking_delta"
                    | "signature_delta"
                    | "compaction_delta"
                    | "citations_delta"
                    | "reasoning_delta"
            )
        );
        if kind.is_none()
            || (tool_block && kind != Some("input_json_delta"))
            || (!known && self.open_tool.is_some())
        {
            return Err(
                self.bad("a delta that cannot be placed (no type, an unknown one, or for a tool block)")
            );
        }
        match kind {
            Some("text_delta") => {
                let Some(t) = str_field("text") else {
                    return Err(self.bad("a text delta whose text is not a string"));
                };
                append(block, "text", t);
                sink.emit(StreamEvent::TextDelta(t));
            }
            Some("input_json_delta") => {
                let Some((_, partial)) = self.open_tool.as_mut().filter(|(open, _)| Some(*open) == index)
                else {
                    return Err(self.bad("input_json_delta for a block that is not the open tool_use"));
                };
                let Some(p) = str_field("partial_json") else {
                    return Err(self.bad("a partial_json that is not a string"));
                };
                partial.push_str(p);
                sink.emit(StreamEvent::ToolInputDelta(p));
                self.delta_seen = true;
                // Input after the stop reason was announced: the message was over, nothing can say what it means.
                if self.stop_reason.is_some() {
                    self.conflict.get_or_insert_with(|| {
                        LlmError::Stream("tool input after the end of the message was announced".into())
                    });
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
            // A gateway (cc-max-proxy) sends the text of a thinking block as `reasoning_delta`.
            Some("reasoning_delta") => {
                let Some(t) = str_field("text") else {
                    return Err(self.bad("a reasoning delta whose text is not a string"));
                };
                if block.get("type").and_then(Value::as_str) != Some("thinking") {
                    return Err(self.bad("a reasoning delta for a block that is not a thinking block"));
                }
                append(block, "thinking", t);
            }
            // A compaction block's summary comes in a delta, and goes back with the next request as it came: without its
            // content the compaction would not take effect. The content is a string (or null), appended; the encrypted
            // form is a string (or null), set.
            Some("compaction_delta") => {
                let Some(obj) = block.as_object_mut() else { return Ok(()) };
                for key in ["content", "encrypted_content"] {
                    match delta.and_then(|d| d.get(key)) {
                        None | Some(Value::Null) => {}
                        Some(Value::String(s)) => match obj.get_mut(key) {
                            Some(Value::String(old)) => old.push_str(s),
                            _ => {
                                obj.insert(key.to_owned(), Value::String(s.clone()));
                            }
                        },
                        Some(_) => return Err(self.bad("a compaction delta whose content is not a string")),
                    }
                }
            }
            // Citations of a text block are kept with it, as they are sent back.
            Some("citations_delta") => {
                let Some(citation) = delta.and_then(|d| d.get("citation")).filter(|c| c.is_object()) else {
                    return Err(self.bad("a citations delta without a citation"));
                };
                if let Some(obj) = block.as_object_mut() {
                    match obj.entry("citations").or_insert(Value::Null) {
                        Value::Array(list) => list.push(citation.clone()),
                        other => *other = Value::Array(vec![citation.clone()]),
                    }
                }
            }
            // A delta this client does not know is ignored when it carries nothing, and fails the turn when it
            // does: a field of a block that is sent back would be lost without a trace.
            _ => {
                if delta.and_then(Value::as_object).is_some_and(|d| d.keys().any(|k| k != "type")) {
                    return Err(self.bad("a delta of a type this client does not know, with content"));
                }
            }
        }
        Ok(())
    }

    fn close_block(&mut self, index: Option<usize>) -> Result<(), LlmError> {
        if index.is_none_or(|i| i >= self.blocks.len()) {
            return Err(self.bad("content_block_stop for an unknown content block"));
        }
        if self.closed.contains(&index.unwrap_or_default()) {
            return Err(self.bad("a content block that is stopped twice"));
        }
        self.closed.push(index.unwrap_or_default());
        if self.open_tool.as_ref().map(|(open, _)| *open) != index {
            return Ok(());
        }
        if self.stop_reason.is_some() {
            self.refuse("a tool_use block stopped after the end of the message was announced");
        }
        let Some((open, partial)) = self.open_tool.take() else {
            return Ok(());
        };
        let started_with = self
            .blocks
            .get(open)
            .and_then(|b| b.get("input"))
            .filter(|i| i.as_object().is_some_and(|o| !o.is_empty()))
            .cloned();
        if started_with.is_some() && self.delta_seen {
            self.refuse("a tool_use block has an input at its start and input deltas as well");
        }
        let parsed: Result<Value, String> = if let Some(whole) = started_with {
            Ok(whole)
        } else if !self.delta_seen {
            Ok(Value::Object(Map::new()))
        } else {
            match strict::parse_str(&partial) {
                Ok(v) if v.is_object() => Ok(v),
                Ok(_) => Err("tool input is not a JSON object".into()),
                Err(e) => Err(format!("tool input is not valid JSON (read strictly): {e}")),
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
        self.build().map_err(|e| {
            let e = self.fail(e, true);
            // A stream that reported no usage at all billed an amount nobody knows, not nothing.
            if e.billing().is_none() {
                e.with_billing(Billing::unknown())
            } else {
                e
            }
        })
    }

    fn build(&mut self) -> Result<Response, LlmError> {
        if self.contradicts() {
            return Err(LlmError::Stream("the usage reports more thinking tokens than output tokens".into()));
        }
        if let Some(conflict) = self.conflict.take() {
            return Err(conflict);
        }
        let refused = self.stop_reason.as_deref() == Some("refusal");
        if self.open_tool.take().is_some() && !refused {
            if self.stop_reason.as_deref() == Some("max_tokens") {
                return Err(LlmError::ToolInput(
                    "max_tokens reached while the tool input was still open".into(),
                ));
            }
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
            Some(other) => StopReason::Other(known_reason(other)),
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
        // Only a turn that ended in `tool_use` has calls to run: an error or unknown stop reason has none.
        if !tool_uses.is_empty() && stop_reason != StopReason::ToolUse && stop_reason != StopReason::MaxTokens
        {
            return Err(LlmError::Stream("a tool call in a turn that did not end in tool_use".into()));
        }
        // A turn runs all its calls or none: when one has an input that is not one strict JSON object, the others
        // are not run either. Each gets an error result, so the model can try again.
        if tool_uses.iter().any(|t| t.invalid.is_some()) {
            for t in tool_uses.iter_mut().filter(|t| t.invalid.is_none()) {
                t.invalid = Some("not run: a call in this turn had invalid arguments".to_owned());
            }
        }
        // Truncation can still yield valid-looking JSON, so a cut-off turn never yields tools.
        if stop_reason == StopReason::MaxTokens && !tool_uses.is_empty() {
            return Err(LlmError::ToolInput(
                "max_tokens reached in a turn with a tool call; its input may be truncated".into(),
            ));
        }
        let billing = self.billing();
        Ok(Response {
            id: std::mem::take(&mut self.id),
            model: std::mem::take(&mut self.model),
            blocks: std::mem::take(&mut self.blocks),
            text,
            tool_uses,
            stop_reason,
            usage: billing.usage,
            known: billing.known,
            reported_cost_usd: billing.reported_cost_usd,
            total_tokens: billing.total_tokens,
            cache_write_5m: billing.cache_write_5m,
            earlier_attempts: Vec::new(),
        })
    }
}

fn append(block: &mut Value, key: &str, extra: &str) {
    if let Some(Value::String(s)) = block.get_mut(key) {
        s.push_str(extra);
    }
}

/// What the usage objects of one response reported, merged: of each count the largest any event gave (what was billed
/// is never less than a count the server reported, and a later event may carry a smaller interim one); a count an
/// event lacks keeps its earlier value.
#[derive(Default, Clone)]
struct Counts {
    usage: Usage,
    /// Which counts were reported. A count the server never sent is unknown, not 0, whether or not input and
    /// output arrived: the flags stay per field.
    seen: UsageKnown,
    /// The largest `output_tokens_details.thinking_tokens`: a part of the output, never more than it.
    thinking: Option<u64>,
    /// The largest cache write count of each lifetime (`cache_creation`), whichever event and place gave it.
    write_5m: Option<u64>,
    write_1h: Option<u64>,
    /// What an Anthropic-compatible router adds to the usage: `cost`, `is_byok` and `cost_details`, merged as
    /// OpenRouter's own usage is (the larger of each amount, any `is_byok` true).
    money: Option<Value>,
    /// OpenRouter's `deferred_tools_details.total_tokens`: tokens of the call that the other counts leave out, a floor
    /// for the total.
    deferred: Option<u64>,
}

impl Counts {
    /// A usage with `iterations` (compaction): the top level counts only the last iteration, the call billed all of
    /// them. Each count is the sum over the iterations, and of that and the top level the larger counts.
    fn merge(&mut self, u: &Value) {
        if let Some(iterations) = u.get("iterations").and_then(Value::as_array) {
            let total = |path: &str| {
                let counts: Vec<u64> = iterations.iter().filter_map(|i| i.pointer(path)?.as_u64()).collect();
                (!counts.is_empty()).then(|| counts.iter().fold(0u64, |a, n| a.saturating_add(*n)))
            };
            let mut sum = Map::new();
            for key in COUNT_FIELDS {
                if key == "cache_creation_input_tokens" {
                    continue;
                }
                if let Some(n) = total(&format!("/{key}")) {
                    sum.insert(key.to_owned(), json!(n));
                }
            }
            // Take the larger of flat and split writes before summing. The next iteration
            // may use only the other spelling. Keep the lifetimes below for pricing.
            let mut writes = None;
            for iteration in iterations {
                let mut part = Self::default();
                part.merge_counts(iteration);
                if part.seen.cache_write || part.write_5m.is_some() || part.write_1h.is_some() {
                    writes = Some(writes.unwrap_or(0u64).saturating_add(part.writes()));
                }
            }
            if let Some(n) = writes {
                sum.insert("cache_creation_input_tokens".to_owned(), json!(n));
            }
            let mut created = Map::new();
            for key in ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"] {
                if let Some(n) = total(&format!("/cache_creation/{key}")) {
                    created.insert(key.to_owned(), json!(n));
                }
            }
            if !created.is_empty() {
                sum.insert("cache_creation".to_owned(), Value::Object(created));
            }
            self.merge_counts(&Value::Object(sum));
        }
        self.merge_counts(u);
    }

    fn merge_counts(&mut self, u: &Value) {
        let set = |count: Option<u64>, slot: &mut u64, seen: &mut bool| {
            if let Some(n) = count {
                *slot = if *seen { (*slot).max(n) } else { n };
                *seen = true;
            }
        };
        let count = |key: &str| u.get(key).and_then(Value::as_u64);
        set(count("input_tokens"), &mut self.usage.input, &mut self.seen.input);
        set(count("output_tokens"), &mut self.usage.output, &mut self.seen.output);
        set(count("cache_read_input_tokens"), &mut self.usage.cache_read, &mut self.seen.cache_read);
        // The flat count is kept apart from the lifetimes until the two are put together (see [`Counts::writes`]).
        let flat = count("cache_creation_input_tokens");
        set(flat, &mut self.usage.cache_write, &mut self.seen.cache_write);
        let nested = |key: &str| u.pointer(&format!("/cache_creation/{key}")).and_then(Value::as_u64);
        let larger = |old: &mut Option<u64>, new: Option<u64>| *old = (*old).max(new);
        larger(&mut self.write_5m, nested("ephemeral_5m_input_tokens"));
        larger(&mut self.write_1h, nested("ephemeral_1h_input_tokens"));
        larger(
            &mut self.thinking,
            u.pointer("/output_tokens_details/thinking_tokens").and_then(Value::as_u64),
        );
        larger(&mut self.deferred, u.pointer("/deferred_tools_details/total_tokens").and_then(Value::as_u64));
        let money: Map<String, Value> = ["cost", "is_byok", "cost_details"]
            .iter()
            .filter_map(|k| u.get(*k).filter(|v| !v.is_null()).map(|v| ((*k).to_owned(), v.clone())))
            .collect();
        if !money.is_empty() {
            crate::openai::merge_usage(self.money.get_or_insert_with(|| json!({})), &Value::Object(money));
        }
    }

    /// The cache writes: each lifetime's largest count summed, and the larger of that and the flat count.
    fn writes(&self) -> u64 {
        let lifetimes = self.write_5m.unwrap_or(0).saturating_add(self.write_1h.unwrap_or(0));
        self.usage.cache_write.max(lifetimes)
    }

    /// Nothing that bills was reported.
    fn is_empty(&self) -> bool {
        self.seen == UsageKnown::NONE
            && self.thinking.is_none()
            && self.write_5m.is_none()
            && self.write_1h.is_none()
            && self.money.is_none()
            && self.deferred.is_none()
    }

    /// The counts disagree with each other, or cannot be checked: thinking tokens are a part of the output, so more
    /// of them than output tokens, or any with no output count, is a contradiction.
    fn contradicts(&self) -> bool {
        self.thinking.is_some_and(|t| !self.seen.output || t > self.usage.output)
    }

    /// The billing of these counts. A cache count the server did not send is unknown, not 0.
    fn billing(&self) -> Billing {
        let known = UsageKnown {
            cache_write: self.seen.cache_write || self.write_5m.is_some() || self.write_1h.is_some(),
            ..self.seen
        };
        let reported_cost_usd = match self.money.as_ref().map(crate::openai::reported_charge) {
            Some(crate::openai::Charge::Known(cost)) => Some(cost),
            // A charge that is only partly known is no cost and no count: the table price is no stand-in for it.
            Some(crate::openai::Charge::Unknown) => return Billing::unknown(),
            Some(crate::openai::Charge::Unreported) | None => None,
        };
        Billing {
            usage: Usage { cache_write: self.writes(), ..self.usage },
            known,
            reported_cost_usd,
            total_tokens: self.deferred,
            cache_write_5m: self.write_5m.unwrap_or(0).min(self.writes()),
        }
    }
}

/// The `usage` objects of an error body or event: at the top level and inside `error`.
fn event_usages(v: &Value) -> impl Iterator<Item = &Value> {
    // Both places count, field by field (the caller keeps the larger figure): an outer usage of 1/1 beside
    // an `error.usage` of 200/20 is a bill of 220. An object with no count ader knows (`null`, `{}`, or only
    // a field it does not read) has nothing to bill.
    [v.get("usage"), v.pointer("/message/usage"), v.pointer("/error/usage")].into_iter().flatten().filter(
        |u| {
            COUNT_FIELDS.iter().any(|k| u.get(*k).and_then(Value::as_u64).is_some())
                || NESTED_COUNTS.iter().any(|p| u.pointer(p).and_then(Value::as_u64).is_some())
                || u.get("iterations").is_some_and(|v| !v.is_null())
                || u.pointer("/deferred_tools_details/total_tokens").is_some_and(|v| !v.is_null())
                || ["cost", "is_byok", "cost_details"].iter().any(|k| u.get(*k).is_some_and(|v| !v.is_null()))
        },
    )
}

/// A usage that cannot be taken as it is: not an object, a recognised count (anywhere in it) that is not a whole number,
/// a cost that is not one, or details and iterations that are not objects and a list of them.
fn usage_malformed(u: &Value) -> bool {
    if u.is_null() {
        return false;
    }
    let Some(o) = u.as_object() else { return true };
    if crate::openai::counts_malformed(u) || crate::openai::money_malformed(o) {
        return true;
    }
    let iterations_bad = match o.get("iterations") {
        None | Some(Value::Null) => false,
        Some(Value::Array(a)) => a.iter().any(|i| !i.is_object()),
        Some(_) => true,
    };
    // The details are objects of counts (or nothing).
    iterations_bad
        || ["cache_creation", "output_tokens_details"].iter().any(|k| match o.get(*k) {
            None | Some(Value::Null) | Some(Value::Object(_)) => false,
            Some(_) => true,
        })
}

/// The counts inside the details objects that [`merge_usage`] reads.
const NESTED_COUNTS: [&str; 3] = [
    "/cache_creation/ephemeral_5m_input_tokens",
    "/cache_creation/ephemeral_1h_input_tokens",
    "/output_tokens_details/thinking_tokens",
];

/// The usage fields that [`merge_usage`] reads.
const COUNT_FIELDS: [&str; 4] =
    ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"];

/// Five minutes is what the API takes without a `ttl`, so such a request looks as it always did.
fn cache_control(ttl: CacheTtl) -> Value {
    match ttl {
        CacheTtl::FiveMinutes => json!({"type": "ephemeral"}),
        CacheTtl::OneHour => json!({"type": "ephemeral", "ttl": ttl.name()}),
    }
}

fn is_blank_text(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("text")
        && block.get("text").and_then(Value::as_str).is_some_and(|t| t.trim().is_empty())
}

/// Request JSON. Deliberately absent: `temperature`/`top_p`/`top_k` (rejected by these
/// models), `thinking` (adaptive by default) and `tool_choice` (auto by default).
pub(crate) fn build_body(req: &Request, eager: bool) -> Value {
    let with_cache = |mut block: Value, cache: bool| {
        if cache {
            block["cache_control"] = cache_control(req.cache_ttl);
        }
        block
    };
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
            // The API refuses blank text, even in an answer it gave itself: an empty text before a tool call would
            // make the next request fail.
            Message::Assistant { blocks } => {
                let sent: Vec<&Value> = blocks.iter().filter(|b| !is_blank_text(b)).collect();
                if !sent.is_empty() {
                    flush(&mut messages, &mut user_blocks);
                    messages.push(json!({"role": "assistant", "content": sent}));
                }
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
            ("ANTHROPIC_API_KEY", "key-1234-abcdefgh"),
            ("ANTHROPIC_AUTH_TOKEN", "token-1234-abcdefgh"),
            ("ANTHROPIC_BASE_URL", "http://proxy.local/"),
        ]))
        .unwrap();
        assert!(matches!(c.auth, Auth::ApiKey(ref k) if k == "key-1234-abcdefgh"));
        assert_eq!(c.url, "http://proxy.local/v1/messages");
        assert!(!c.eager);

        let c = Anthropic::from_lookup(env(&[("ANTHROPIC_AUTH_TOKEN", "token-1234-abcdefgh")])).unwrap();
        assert!(matches!(c.auth, Auth::BearerToken(ref t) if t == "token-1234-abcdefgh"));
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
            cache_ttl: CacheTtl::default(),
            token_allowance: None,
        };
        assert_eq!(build_body(&req, true)["tools"][0]["eager_input_streaming"], true);
        assert!(build_body(&req, false)["tools"][0].get("eager_input_streaming").is_none());
    }
}

#[cfg(test)]
mod base_url_tests {
    use super::*;

    #[test]
    fn a_base_url_with_a_credential_is_refused_and_never_printed() {
        let get = |k: &str| match k {
            "ANTHROPIC_API_KEY" => Some("key-1234-abcdefgh".to_owned()),
            "ANTHROPIC_BASE_URL" => Some("https://proxy.local/v1?key=QUERYSECRET".to_owned()),
            _ => None,
        };
        let e = Anthropic::from_lookup(get).expect_err("refused");
        assert!(!format!("{e} {e:?}").contains("QUERYSECRET"));
        let client = Anthropic::new(
            "https://u:USERSECRET@proxy.local/v1?key=QS".into(),
            Auth::ApiKey("key-1234-abcdefgh".into()),
        );
        let shown = format!("{client:?}");
        assert!(!shown.contains("USERSECRET") && !shown.contains("QS"), "{shown}");
    }
}
