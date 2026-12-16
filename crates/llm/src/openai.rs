//! OpenAI-compatible Chat Completions client (blocking, streaming): OpenAI, OpenRouter and
//! local servers (llama.cpp, vLLM, Ollama's `/v1`).
//!
//! The agent loop keeps its history as Anthropic-shaped content blocks (`text`, `tool_use`).
//! This client builds the same blocks from the stream and converts them back to
//! `assistant.tool_calls` and `tool` messages on every request. The conversion is a pure
//! function of the history, so each request starts with the bytes of the previous one
//! (OpenAI-style caching matches prefixes automatically; there are no breakpoints to place and
//! nothing is padded to reach a cache threshold).

use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::error::LlmError;
use crate::http::{
    error_secrets, error_text, known_reason, new_agent, redact_secrets, safe_url, secret_forms, with_retries,
    Call, Chunks, Failure, Sink,
};
use crate::sse::SseParser;
use crate::{
    Billing, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage, UsageKnown,
};

pub(crate) const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub(crate) const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// What the server behind the base URL is known to accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiFlavor {
    /// api.openai.com: `max_completion_tokens`, `reasoning_effort` (reasoning models only).
    OpenAi,
    /// OpenRouter: `max_tokens`, `reasoning: {effort}`, reports `usage.cost`.
    OpenRouter,
    /// Any other server: only the common subset, no reasoning parameter.
    Compatible,
}

pub struct OpenAi {
    agent: ureq::Agent,
    /// Validated by the caller: no userinfo, query or fragment, so it is safe to print.
    url: String,
    /// Sent as `Authorization: Bearer`. Never printed.
    key: Option<String>,
    /// The key as the environment held it and trimmed: removed from every error text.
    secrets: Vec<String>,
    flavor: OpenAiFlavor,
    /// Why every request is refused: a key the redactor could not mask (see `Anthropic`).
    refused: Option<String>,
    /// The price table applies only to the real OpenAI API; a local server may serve any model.
    priced: bool,
    backoff: Duration,
    /// Ids of the conversation (those the server sent and those ader made up), so that a made-up
    /// id never repeats one.
    ids: IdBook,
}

/// Hands out `call_ader_N` ids that no call of the conversation has yet.
struct IdBook {
    next: AtomicU64,
    seen: Mutex<HashSet<String>>,
}

impl IdBook {
    fn note(&self, id: &str) {
        if let Ok(mut seen) = self.seen.lock() {
            seen.insert(id.to_owned());
        }
    }

    fn fresh(&self) -> String {
        loop {
            let id = format!("call_ader_{}", self.next.fetch_add(1, Ordering::Relaxed));
            if self.seen.lock().map_or(true, |mut seen| seen.insert(id.clone())) {
                return id;
            }
        }
    }
}

impl fmt::Debug for OpenAi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAi")
            .field("url", &safe_url(&self.url))
            .field("flavor", &self.flavor)
            .field("key", &self.key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl OpenAi {
    /// `base_url` is the API root, such as `https://api.openai.com/v1`; the endpoint is
    /// `<base_url>/chat/completions`. It must not carry credentials (see `provider::select`).
    pub fn new(flavor: OpenAiFlavor, base_url: String, key: Option<String>) -> Self {
        let base = base_url.trim_end_matches('/');
        // A blank key is no key, as for a variable that is set to nothing.
        let key = key.filter(|k| !k.trim().is_empty());
        Self {
            agent: new_agent(),
            url: format!("{base}/chat/completions"),
            refused: key.as_deref().and_then(|k| ader_credentials::check_key("the API key", k).err()),
            secrets: key.as_deref().map(secret_forms).unwrap_or_default(),
            key: key.map(|k| k.trim().to_owned()),
            flavor,
            priced: flavor == OpenAiFlavor::OpenAi && base == OPENAI_BASE_URL,
            backoff: Duration::from_millis(500),
            ids: IdBook { next: AtomicU64::new(1), seen: Mutex::default() },
        }
    }

    /// Base delay for retries (doubled per attempt). `retry-after` takes precedence.
    pub fn with_retry_backoff(mut self, base: Duration) -> Self {
        self.backoff = base;
        self
    }

    fn attempt(&self, body: &[u8], cancel: &AtomicBool, sink: &mut Sink<'_>) -> Result<Response, Failure> {
        let mut headers =
            vec![("content-type", "application/json".to_owned()), ("accept", "text/event-stream".to_owned())];
        if let Some(key) = &self.key {
            headers.push(("authorization", format!("Bearer {key}")));
        }
        let call = Call { agent: self.agent.clone(), url: self.url.clone(), headers, body: body.to_vec() };
        let secrets = error_secrets(&self.secrets);
        let chunks = Chunks::open(call, cancel, &|status, raw, retry_after| {
            http_error(status, raw, retry_after, &secrets)
        })?;
        read_stream(&chunks, cancel, sink, &self.ids).map_err(Failure::from)
    }
}

impl Provider for OpenAi {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        if let Some(why) = &self.refused {
            return Err(LlmError::Setup(why.clone()));
        }
        let body = build_body(req, self.flavor);
        for message in &req.messages {
            if let Message::Assistant { blocks } = message {
                for id in blocks.iter().filter_map(|b| b.get("id").and_then(Value::as_str)) {
                    self.ids.note(id);
                }
            }
        }
        let mut sink = Sink { f: on_event, count: 0 };
        // A server can echo the request headers in an error body or an error event.
        with_retries(self.backoff, cancel, &mut sink, req.token_allowance, |sink| {
            self.attempt(&body, cancel, sink)
        })
        .map_err(|e| e.redact(&|text| redact_secrets(text, &error_secrets(&self.secrets))))
    }

    fn price(&self, model: &str, usage: &Usage) -> Option<f64> {
        if self.priced {
            openai_cost_usd(model, usage)
        } else {
            None
        }
    }
}

/// (input, cached input, output) in USD per million tokens, for the aliases and the dated
/// snapshots known to cost the same.
fn openai_prices(model: &str) -> Option<(f64, f64, f64)> {
    match model {
        "gpt-4o" | "gpt-4o-2024-08-06" | "gpt-4o-2024-11-20" => Some((2.50, 1.25, 10.00)),
        "gpt-4o-mini" | "gpt-4o-mini-2024-07-18" => Some((0.15, 0.075, 0.60)),
        "gpt-4.1" | "gpt-4.1-2025-04-14" => Some((2.00, 0.50, 8.00)),
        "gpt-4.1-mini" | "gpt-4.1-mini-2025-04-14" => Some((0.40, 0.10, 1.60)),
        "gpt-4.1-nano" | "gpt-4.1-nano-2025-04-14" => Some((0.10, 0.025, 0.40)),
        _ => None,
    }
}

/// Most completion tokens the API accepts for a model, where known; a larger request is a 400.
fn openai_completion_cap(model: &str) -> Option<u32> {
    if model.starts_with("gpt-4o") {
        Some(16_384)
    } else if model.starts_with("gpt-4.1") {
        Some(32_768)
    } else {
        None
    }
}

/// Models that take `reasoning_effort`; the others answer a 400 to it.
fn takes_reasoning_effort(model: &str) -> bool {
    ["o1", "o3", "o4", "gpt-5"].iter().any(|p| model.starts_with(p))
}

/// Cost of one response in USD at OpenAI's list prices, or `None` for a model not in the
/// table. Cache writes cost the same as uncached input there.
pub fn openai_cost_usd(model: &str, usage: &Usage) -> Option<f64> {
    let (input, cached, output) = openai_prices(model)?;
    let total = (usage.input.saturating_add(usage.cache_write)) as f64 * input
        + usage.cache_read as f64 * cached
        + usage.output as f64 * output;
    Some(total / 1_000_000.0)
}

/// The server can echo the request headers in an error body, so the credential is removed before
/// the text is cut to its length limit (a cut could leave all but a few characters of a key). A body
/// that carries `usage` was billed: the error says so.
fn http_error(status: u16, raw: &[u8], retry_after: Option<Duration>, secrets: &[String]) -> LlmError {
    let parsed: Option<Value> = serde_json::from_slice(raw).ok();
    let err = parsed.as_ref().and_then(|v| v.get("error"));
    let message = match err {
        Some(Value::String(s)) => s.clone(),
        Some(e) => e.get("message").and_then(Value::as_str).map(str::to_owned).unwrap_or_default(),
        None => String::new(),
    };
    let message = if !message.is_empty() {
        redact_secrets(&message, secrets)
    } else if raw.is_empty() {
        format!("HTTP {status}")
    } else {
        error_text(raw, secrets)
    };
    let (kind, code) = error_kind_and_code(err);
    let error = classify(status, &kind, code.as_deref(), message, retry_after);
    match parsed.as_ref().and_then(|v| v.get("usage")).filter(|u| u.is_object()) {
        Some(u) => error.with_billing(normalize_usage(u).billing()),
        None => error,
    }
}

/// `error.type` and `error.code`; the code is a string for OpenAI and a number for OpenRouter.
fn error_kind_and_code(err: Option<&Value>) -> (String, Option<String>) {
    let kind = err.and_then(|e| e.get("type")).and_then(Value::as_str).unwrap_or("unknown").to_owned();
    let code = match err.and_then(|e| e.get("code")) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    (kind, code)
}

/// Maps a status (0 when only a code is known) to an error variant. Branches on status and
/// `error.code`, never on the message.
fn classify(
    status: u16,
    kind: &str,
    code: Option<&str>,
    message: String,
    retry_after: Option<Duration>,
) -> LlmError {
    let status = if status == 0 { code.and_then(|c| c.parse().ok()).unwrap_or(0) } else { status };
    match status {
        // An exhausted quota or balance is not a rate limit: waiting does not help.
        402 => LlmError::SpendLimitReached(message),
        429 if code == Some("insufficient_quota") => LlmError::SpendLimitReached(message),
        503 | 529 => LlmError::Overloaded,
        422 => LlmError::InvalidRequest(message),
        _ => LlmError::from_api(status, kind, None, message, retry_after),
    }
}

fn read_stream(
    chunks: &Chunks,
    cancel: &AtomicBool,
    sink: &mut Sink<'_>,
    ids: &IdBook,
) -> Result<Response, LlmError> {
    let mut parser = SseParser::default();
    let mut acc = Accumulator::default();
    loop {
        let chunk = match chunks.next(cancel) {
            Ok(Some(c)) => c,
            // Some servers close the connection without `[DONE]`; what matters is `finish_reason`.
            Ok(None) if acc.finish.is_some() => return acc.finish(ids),
            Ok(None) => {
                return Err(acc.fail(LlmError::Stream("connection closed before finish_reason".into())))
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
                Ok(true) => return acc.finish(ids),
                Ok(false) => {}
                Err(e) => return Err(acc.fail(e)),
            }
        }
    }
}

#[derive(Default)]
struct PartialCall {
    index: Option<u64>,
    id: String,
    name: String,
    args: String,
    announced: bool,
}

impl PartialCall {
    /// Named, with arguments that already form a whole JSON object. The cheap test comes first: a
    /// long argument text streamed in many fragments must not be parsed at every one.
    fn complete(&self) -> bool {
        !self.name.is_empty() && self.args.trim_end().ends_with('}') && parse_input(&self.args).is_ok()
    }
}

/// Builds the response from stream chunks.
#[derive(Default)]
struct Accumulator {
    id: String,
    model: String,
    text: String,
    refusal: String,
    calls: Vec<PartialCall>,
    /// OpenRouter's opaque reasoning blocks, in the order received.
    reasoning_details: Vec<Value>,
    finish: Option<String>,
    usage: Option<Value>,
    /// The server used the deprecated `function_call`. The turn fails, but only once the stream is
    /// read to its end, so that the usage chunk after it is still booked.
    legacy_call: bool,
    /// Two calls that cannot be told apart, or one call with two identities. Like `legacy_call`, it
    /// fails the turn only at the end of the stream, after the usage that follows has been read.
    identity_error: Option<&'static str>,
}

impl Accumulator {
    /// What was billed so far. Usage usually arrives only in the last chunk, so an error before it
    /// carries none.
    fn billing(&self) -> Option<Billing> {
        self.usage.as_ref().map(|u| normalize_usage(u).billing())
    }

    /// Whether the server has streamed anything the model produced.
    fn has_output(&self) -> bool {
        !(self.text.is_empty()
            && self.refusal.is_empty()
            && self.calls.is_empty()
            && self.reasoning_details.is_empty()
            && !self.legacy_call
            && self.finish.is_none())
    }

    /// A call that broke off after output but before its usage was billed, in an amount nobody
    /// knows: booked as such, so that the dollar and token guards cannot take it for free.
    fn fail(&self, e: LlmError) -> LlmError {
        let unknown = Billing {
            usage: Usage::default(),
            known: UsageKnown::NONE,
            reported_cost_usd: None,
            total_tokens: None,
        };
        match self.billing() {
            Some(b) => e.with_billing(b),
            // A cancelled stream may never deliver its usage chunk: what it streamed was billed.
            None if self.has_output() => e.with_billing(unknown),
            None => e,
        }
    }

    /// Returns `true` at `[DONE]`.
    fn handle(&mut self, data: &str, sink: &mut Sink<'_>) -> Result<bool, LlmError> {
        if data.trim() == "[DONE]" {
            return Ok(true);
        }
        let chunk: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Stream(format!("malformed stream chunk (invalid JSON): {e}")))?;
        if let Some(id) = chunk.get("id").and_then(Value::as_str).filter(|_| self.id.is_empty()) {
            self.id = id.to_owned();
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str).filter(|_| self.model.is_empty()) {
            self.model = model.to_owned();
        }
        // Before the error: a chunk can carry both, and the usage was billed.
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            merge_usage(self.usage.get_or_insert_with(|| json!({})), u);
        }
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            return Err(self.stream_error(err, sink));
        }
        let choices = match chunk.get("choices") {
            None | Some(Value::Null) => return Ok(false),
            Some(Value::Array(c)) => c,
            Some(_) => {
                return Err(LlmError::Stream("malformed stream chunk: `choices` is not an array".into()))
            }
        };
        // One completion is requested; a server that returns more gets only the first read.
        let Some(choice) = choices.iter().find(|c| c.get("index").and_then(Value::as_u64).unwrap_or(0) == 0)
        else {
            return Ok(false);
        };
        if let Some(delta) = choice.get("delta").filter(|d| d.is_object()) {
            if let Some(t) = delta.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                self.text.push_str(t);
                sink.emit(StreamEvent::TextDelta(t));
            }
            if let Some(t) = delta.get("refusal").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                self.refusal.push_str(t);
                sink.emit(StreamEvent::TextDelta(t));
            }
            if delta.get("function_call").is_some_and(|f| !f.is_null()) {
                self.legacy_call = true;
            }
            if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
                for d in details {
                    self.reasoning_detail(d);
                }
            }
            match delta.get("tool_calls") {
                None | Some(Value::Null) => {}
                Some(Value::Array(fragments)) => {
                    for f in fragments {
                        self.fragment(f, sink)?;
                    }
                }
                Some(_) => {
                    return Err(LlmError::Stream(
                        "malformed stream chunk: `tool_calls` is not an array".into(),
                    ))
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            // A later chunk must not turn a cut-off or failed turn into a successful one.
            match &self.finish {
                Some(first) if first != reason => {
                    return Err(LlmError::Stream(format!(
                        "conflicting finish_reason: `{}`, then `{}`",
                        known_reason(first),
                        known_reason(reason)
                    )))
                }
                _ => self.finish = Some(reason.to_owned()),
            }
        }
        Ok(false)
    }

    /// A reasoning block arrives in fragments that share an `index` and `type`; their text
    /// is joined and the last signature wins. Order and every other field stay as sent,
    /// because OpenRouter wants the blocks back unmodified.
    fn reasoning_detail(&mut self, d: &Value) {
        let key = |v: &Value| (v.get("index").and_then(Value::as_u64), v.get("type").cloned());
        let same =
            d.get("index").is_some().then(|| self.reasoning_details.iter().rposition(|e| key(e) == key(d)));
        if let (Some(Some(at)), Some(new)) = (same, d.as_object()) {
            if let Some(old) = self.reasoning_details[at].as_object_mut() {
                for (k, v) in new {
                    match (old.get_mut(k), v) {
                        (Some(Value::String(a)), Value::String(b))
                            if matches!(k.as_str(), "text" | "summary" | "data") =>
                        {
                            a.push_str(b);
                        }
                        _ => {
                            old.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        } else {
            self.reasoning_details.push(d.clone());
        }
    }

    /// Which call a `tool_calls` entry belongs to. `index` is authoritative; a call that has the
    /// `id` but no index yet (the index arrived after the id) takes it, and so does the only unfinished
    /// call without an index when the fragment names no id and no other function (a late index that does
    /// not repeat the id). Without an index the
    /// `id` finds the call wherever it is (ids may repeat in every fragment and interleave).
    /// With neither, the fragment continues the last call, unless it opens a new one: a
    /// complete object-valued call, or a named call after one whose arguments are complete.
    fn slot(&self, index: Option<u64>, id: Option<&str>, name: Option<&str>, whole: bool) -> Option<usize> {
        if let Some(i) = index {
            if let Some(at) = self.calls.iter().position(|c| c.index == Some(i)) {
                return Some(at);
            }
            if let Some(id) = id {
                return self.calls.iter().position(|c| c.index.is_none() && c.id == id);
            }
            // No id either: the index is a late one for the single unfinished call that has none and
            // that this fragment can continue (it does not name another function). A complete call
            // takes nothing more, and anything else is a call of its own.
            let mut open = self.calls.iter().enumerate().filter(|(_, c)| {
                c.index.is_none() && !c.complete() && name.is_none_or(|n| c.name.is_empty() || c.name == n)
            });
            return match (open.next(), open.next()) {
                (Some((at, _)), None) => Some(at),
                _ => None,
            };
        }
        if let Some(id) = id {
            return self.calls.iter().position(|c| c.id == id);
        }
        let last = self.calls.len().checked_sub(1)?;
        let opens_new = (whole || name.is_some()) && self.calls[last].complete();
        (!opens_new).then_some(last)
    }

    /// One `tool_calls` entry of a delta. The first fragment of a call has its `id` and
    /// `function.name`; later ones only carry `function.arguments`.
    fn fragment(&mut self, f: &Value, sink: &mut Sink<'_>) -> Result<(), LlmError> {
        // Once the turn is known to be broken nothing more is collected; the stream is still read on, for its usage.
        if self.identity_error.is_some() {
            return Ok(());
        }
        let index = f.get("index").and_then(Value::as_u64);
        let id = f.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let function = f.get("function");
        let name = function.and_then(|x| x.get("name")).and_then(Value::as_str).filter(|n| !n.is_empty());
        let arguments = function.and_then(|x| x.get("arguments"));
        // A few servers send the finished arguments as an object, not as JSON text.
        let whole = matches!(arguments, Some(Value::Object(_)));
        let at = match self.slot(index, id, name, whole) {
            Some(at) => at,
            None => {
                self.calls.push(PartialCall { index, ..PartialCall::default() });
                self.calls.len() - 1
            }
        };
        let call = &mut self.calls[at];
        let args = match arguments {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
        };
        // A call that is complete takes no further payload, whatever id or index the fragment carries: it
        // is a second call with the identity of the first, which cannot be told apart from it, and joining
        // them would only run garbage.
        if args.as_ref().is_some_and(|a| !a.trim().is_empty()) && call.complete() {
            self.identity_error = Some("two tool calls of one turn have the same id or index");
            return Ok(());
        }
        // One call has one identity: an id or an index that contradicts it is not joined to it.
        if id.is_some_and(|id| !call.id.is_empty() && call.id != id)
            || index.is_some_and(|i| call.index.is_some_and(|known| known != i))
        {
            self.identity_error =
                Some("conflicting tool call identity: one call was given two ids or indexes");
            return Ok(());
        }
        call.index = call.index.or(index);
        if let Some(id) = id.filter(|_| call.id.is_empty()) {
            call.id = id.to_owned();
        }
        // Some servers repeat the name in every fragment; the first one counts.
        if let Some(name) = name.filter(|_| call.name.is_empty()) {
            call.name = name.to_owned();
        }
        if !call.announced && !call.name.is_empty() {
            call.announced = true;
            sink.emit(StreamEvent::ToolUseStart { name: &call.name });
        }
        if let Some(a) = args.filter(|a| !a.is_empty()) {
            call.args.push_str(&a);
            sink.emit(StreamEvent::ToolInputDelta(&a));
        }
        Ok(())
    }

    /// Before any output the error may be transient and retryable, so classify it like an
    /// HTTP error; afterwards it is a plain stream failure.
    fn stream_error(&self, err: &Value, sink: &Sink<'_>) -> LlmError {
        let message = match err {
            Value::String(s) => s.clone(),
            e => e.get("message").and_then(Value::as_str).unwrap_or("no message").to_owned(),
        };
        let (kind, code) = error_kind_and_code(Some(err));
        // A finish reason was output already: the call was billed and a retry would run it twice.
        if sink.count == 0 && !self.has_output() {
            classify(0, &kind, code.as_deref(), message, None)
        } else {
            LlmError::Stream(format!("{kind}: {message}"))
        }
    }

    fn finish(mut self, ids: &IdBook) -> Result<Response, LlmError> {
        self.build(ids).map_err(|e| self.fail(e))
    }

    fn build(&mut self, ids: &IdBook) -> Result<Response, LlmError> {
        if let Some(message) = self.identity_error {
            return Err(LlmError::Stream(message.into()));
        }
        if self.legacy_call {
            return Err(LlmError::Stream(
                "the server sent the deprecated `function_call` instead of `tool_calls`; it is not supported"
                    .into(),
            ));
        }
        let Some(finish) = self.finish.clone() else {
            return Err(LlmError::Stream("stream ended without finish_reason".into()));
        };
        // Supplied ids first, so that a made-up id cannot repeat one that comes later.
        let mut supplied = std::collections::HashSet::new();
        for call in &self.calls {
            if !call.id.is_empty() {
                // A result is paired with its call by id: two calls with one id cannot be told apart.
                if !supplied.insert(call.id.as_str()) {
                    return Err(LlmError::Stream(
                        "two tool calls of one turn have the same id or index".into(),
                    ));
                }
                ids.note(&call.id);
            }
        }
        let stop_reason = match finish.as_str() {
            "stop" => StopReason::EndTurn,
            "tool_calls" => StopReason::ToolUse,
            // The legacy shape has no call that could run or be replayed: not a tool turn.
            "function_call" => {
                return Err(LlmError::Stream(
                    "the provider ended the turn with the deprecated finish_reason `function_call`".into(),
                ))
            }
            "length" => StopReason::MaxTokens,
            "content_filter" => StopReason::Refusal,
            // A failed turn is no turn: its tool calls must not run.
            "error" => {
                return Err(LlmError::Stream("the provider ended the turn with finish_reason `error`".into()))
            }
            _ if !self.calls.is_empty() => {
                return Err(LlmError::Stream(format!(
                    "unknown finish_reason `{}` in a turn with tool calls",
                    known_reason(&finish)
                )))
            }
            other => StopReason::Other(known_reason(other)),
        };
        let stop_reason = if self.refusal.is_empty() { stop_reason } else { StopReason::Refusal };
        let refused = stop_reason == StopReason::Refusal;
        self.text.push_str(&self.refusal);
        let mut blocks = Vec::new();
        if !self.reasoning_details.is_empty() {
            blocks.push(json!({"type": "reasoning_details", "details": self.reasoning_details}));
        }
        if !self.text.is_empty() {
            blocks.push(json!({"type": "text", "text": self.text}));
        }
        let mut tool_uses = Vec::new();
        // A refusal can cut a call off mid-input and the partial output is to be discarded.
        for call in self.calls.iter().filter(|_| !refused) {
            let id = if call.id.is_empty() { ids.fresh() } else { call.id.clone() };
            let (input, invalid) = match parse_input(&call.args) {
                Ok(v) => (v, None),
                // The block is replayed in the next request, so it needs a valid input.
                Err(reason) => {
                    (Value::Object(Map::new()), Some(format!("{reason}; raw input: {}", call.args)))
                }
            };
            blocks.push(json!({"type": "tool_use", "id": id, "name": call.name, "input": input}));
            tool_uses.push(ToolUse { id, name: call.name.clone(), input, invalid });
        }
        // Truncation can still yield valid-looking JSON, so a cut-off turn never yields tools.
        if stop_reason == StopReason::MaxTokens && !tool_uses.is_empty() {
            return Err(LlmError::ToolInput(
                "max_tokens reached in a turn with a tool call; its input may be truncated".into(),
            ));
        }
        let billing = self.billing().unwrap_or(Billing {
            usage: Usage::default(),
            known: UsageKnown::NONE,
            reported_cost_usd: None,
            total_tokens: None,
        });
        Ok(Response {
            id: std::mem::take(&mut self.id),
            model: std::mem::take(&mut self.model),
            blocks,
            text: std::mem::take(&mut self.text),
            tool_uses,
            stop_reason,
            usage: billing.usage,
            known: billing.known,
            reported_cost_usd: billing.reported_cost_usd,
            total_tokens: billing.total_tokens,
            earlier_attempts: Vec::new(),
        })
    }
}

/// Fills `into` from `more`: a field `more` has replaces the one in `into`, nested objects are
/// merged the same way, and a field `more` lacks (or sends as null) is kept. The usage of a stream
/// can arrive in pieces, the later ones partial.
fn merge_usage(into: &mut Value, more: &Value) {
    match (into, more) {
        (Value::Object(into), Value::Object(more)) => {
            for (k, v) in more.iter().filter(|(_, v)| !v.is_null()) {
                match into.get_mut(k) {
                    Some(old) => merge_usage(old, v),
                    None => {
                        into.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (into, more) => *into = more.clone(),
    }
}

fn parse_input(partial: &str) -> Result<Value, String> {
    if partial.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    match serde_json::from_str::<Value>(partial) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err("tool input is not a JSON object".into()),
        Err(e) => Err(format!("tool input is not valid JSON: {e}")),
    }
}

/// The usage object of the last chunk, normalised.
pub(crate) struct Normalized {
    pub(crate) usage: Usage,
    pub(crate) known: UsageKnown,
    /// OpenRouter's `usage.cost` (USD).
    pub(crate) cost: Option<f64>,
    /// `total_tokens`, for when the parts are missing.
    pub(crate) total: Option<u64>,
}

impl Normalized {
    fn billing(&self) -> Billing {
        Billing {
            usage: self.usage,
            known: self.known,
            reported_cost_usd: self.cost,
            total_tokens: self.total,
        }
    }
}

/// Splits the API's usage object into the four counts ader tracks, without counting a token
/// twice, and says which of them the server reported.
///
/// `prompt_tokens` includes the cached part (`prompt_tokens_details.cached_tokens`, or
/// DeepSeek's `prompt_cache_hit_tokens`) and, on OpenRouter, the part written to the cache
/// (`prompt_tokens_details.cache_write_tokens`). `input` is what is left, the uncached prompt,
/// like Anthropic's `input_tokens`. `completion_tokens` already includes reasoning tokens.
/// A server that sends `total_tokens` and only one of the two parts gets the other derived
/// from it. OpenAI reports no cache writes, so `cache_write` stays unknown there. A missing
/// field is unknown, never 0. Input and output are tracked separately.
pub(crate) fn normalize_usage(u: &Value) -> Normalized {
    let num = |v: Option<&Value>| v.and_then(Value::as_u64);
    let details = u.get("prompt_tokens_details");
    let total = num(u.get("total_tokens"));
    let (prompt, completion) = match (num(u.get("prompt_tokens")), num(u.get("completion_tokens")), total) {
        // A part is derived only when the total covers the other one; a total that contradicts it
        // leaves the part unknown, so the total itself is what the budget counts.
        (Some(p), None, Some(t)) if t >= p => (Some(p), Some(t - p)),
        (None, Some(c), Some(t)) if t >= c => (Some(t - c), Some(c)),
        (p, c, _) => (p, c),
    };
    let read =
        num(details.and_then(|d| d.get("cached_tokens"))).or_else(|| num(u.get("prompt_cache_hit_tokens")));
    let write = num(details.and_then(|d| d.get("cache_write_tokens")))
        .or_else(|| num(details.and_then(|d| d.get("cache_write"))));
    let known = UsageKnown {
        input: prompt.is_some(),
        output: completion.is_some(),
        cache_read: read.is_some(),
        cache_write: write.is_some(),
    };
    let usage = Usage {
        input: prompt.unwrap_or(0).saturating_sub(read.unwrap_or(0)).saturating_sub(write.unwrap_or(0)),
        output: completion.unwrap_or(0),
        cache_read: read.unwrap_or(0),
        cache_write: write.unwrap_or(0),
    };
    let cost = u.get("cost").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0);
    Normalized { usage, known, cost, total }
}

/// The assistant history entry back to a Chat Completions message.
fn assistant_message(blocks: &[Value]) -> Value {
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut details = None;
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or_default()),
            Some("tool_use") => calls.push(json!({
                "id": b.get("id").and_then(Value::as_str).unwrap_or_default(),
                "type": "function",
                "function": {
                    "name": b.get("name").and_then(Value::as_str).unwrap_or_default(),
                    // serde_json sorts object keys, so the same input always gives the same bytes.
                    "arguments": b.get("input").cloned().unwrap_or_else(|| json!({})).to_string(),
                },
            })),
            Some("reasoning_details") => details = b.get("details").cloned(),
            // Anthropic thinking and unknown block types have no Chat Completions counterpart.
            _ => {}
        }
    }
    let content = if text.is_empty() && !calls.is_empty() { Value::Null } else { Value::String(text) };
    let mut message = json!({"role": "assistant", "content": content});
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
    }
    if let Some(details) = details {
        message["reasoning_details"] = details;
    }
    message
}

/// Request JSON. The prefix order is fixed: one system message, then the history in order.
/// Cache flags are ignored: this API caches matching prefixes by itself.
fn body_value(req: &Request, flavor: OpenAiFlavor) -> Vec<(&'static str, Value)> {
    let mut messages: Vec<Value> = Vec::new();
    if !req.system.is_empty() {
        let text = req.system.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join("\n\n");
        messages.push(json!({"role": "system", "content": text}));
    }
    for m in &req.messages {
        messages.push(match m {
            Message::User { text, .. } => json!({"role": "user", "content": text}),
            Message::ToolResult { tool_use_id, content, .. } => {
                json!({"role": "tool", "tool_call_id": tool_use_id, "content": content})
            }
            Message::Assistant { blocks } => assistant_message(blocks),
        });
    }
    let mut max = req.max_tokens;
    if flavor == OpenAiFlavor::OpenAi {
        // The configured limit is a default for Anthropic's models; OpenAI rejects more than a model allows.
        max = openai_completion_cap(&req.model).map_or(max, |cap| max.min(cap));
    }
    let mut body: Vec<(&'static str, Value)> = vec![
        ("model", json!(req.model)),
        ("stream", json!(true)),
        ("stream_options", json!({"include_usage": true})),
        (if flavor == OpenAiFlavor::OpenAi { "max_completion_tokens" } else { "max_tokens" }, json!(max)),
    ];
    if let Some(effort) = &req.effort {
        match flavor {
            // OpenAI knows low, medium and high everywhere; the levels above map to high.
            OpenAiFlavor::OpenAi if takes_reasoning_effort(&req.model) => {
                let level = if matches!(effort.as_str(), "xhigh" | "max") { "high" } else { effort };
                body.push(("reasoning_effort", json!(level)));
            }
            OpenAiFlavor::OpenRouter => {
                body.push(("reasoning", json!({"effort": if effort == "max" { "xhigh" } else { effort }})));
            }
            OpenAiFlavor::OpenAi | OpenAiFlavor::Compatible => {}
        }
    }
    body.push((
        "tools",
        json!([{
            "type": "function",
            "function": {
                "name": req.tool.name,
                "description": req.tool.description,
                "parameters": req.tool.input_schema,
            },
        }]),
    ));
    body.push(("messages", Value::Array(messages)));
    body
}

/// The request body as bytes. `messages` is the last key and the only part that grows, so
/// the body of one turn minus its closing `]}` is a byte prefix of the next turn's body.
pub(crate) fn build_body(req: &Request, flavor: OpenAiFlavor) -> Vec<u8> {
    let parts: Vec<String> = body_value(req, flavor)
        .into_iter()
        .map(|(key, value)| format!("{}:{value}", Value::String(key.to_owned())))
        .collect();
    format!("{{{}}}", parts.join(",")).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(u: Value) -> (Usage, UsageKnown, Option<f64>, Option<u64>) {
        let n = normalize_usage(&u);
        (n.usage, n.known, n.cost, n.total)
    }

    const KNOWN_NO_WRITE: UsageKnown =
        UsageKnown { input: true, output: true, cache_read: true, cache_write: false };

    #[test]
    fn only_listed_snapshots_use_an_alias_price() {
        assert_eq!(openai_prices("gpt-4o-2024-08-06"), openai_prices("gpt-4o"));
        assert_eq!(openai_prices("gpt-4.1-mini-2025-04-14"), openai_prices("gpt-4.1-mini"));
        assert_eq!(openai_prices("gpt-4o-mini"), Some((0.15, 0.075, 0.60)));
        // gpt-4o-2024-05-13 has its own, higher price; an unlisted date is not guessed.
        assert_eq!(openai_prices("gpt-4o-2024-05-13"), None);
        assert_eq!(openai_prices("gpt-4o-2099-01-01"), None);
        assert_eq!(openai_prices("gpt-4o-x"), None);
        assert_eq!(openai_prices("o3"), None);
    }

    #[test]
    fn openai_usage_does_not_count_cached_tokens_twice() {
        // prompt_tokens includes the 1920 cached ones; completion_tokens includes the reasoning ones.
        let (usage, known, cost, total) = norm(json!({
            "prompt_tokens": 2006, "completion_tokens": 300, "total_tokens": 2306,
            "prompt_tokens_details": {"cached_tokens": 1920, "audio_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 128}
        }));
        assert_eq!(usage, Usage { input: 86, output: 300, cache_read: 1920, cache_write: 0 });
        // OpenAI reports no cache writes: unknown, not 0.
        assert_eq!(known, KNOWN_NO_WRITE);
        assert_eq!((cost, total), (None, Some(2306)));
        assert_eq!(usage.input + usage.cache_read, 2006);
    }

    #[test]
    fn openrouter_usage_with_cache_write_and_cost() {
        let (usage, known, cost, _) = norm(json!({
            "prompt_tokens": 1500, "completion_tokens": 40, "total_tokens": 1540, "cost": 0.000215,
            "prompt_tokens_details": {"cached_tokens": 1000, "cache_write_tokens": 400}
        }));
        assert_eq!(usage, Usage { input: 100, output: 40, cache_read: 1000, cache_write: 400 });
        assert_eq!(known, UsageKnown::ALL);
        assert_eq!(cost, Some(0.000215));
    }

    #[test]
    fn missing_fields_are_unknown_not_zero() {
        let (usage, known, cost, total) = norm(json!({"prompt_tokens": 10, "completion_tokens": 2}));
        assert_eq!(usage, Usage { input: 10, output: 2, cache_read: 0, cache_write: 0 });
        assert_eq!(known, UsageKnown { input: true, output: true, cache_read: false, cache_write: false });
        assert_eq!((cost, total), (None, None));
        assert_eq!(norm(json!({})).1, UsageKnown::NONE);
        // An explicit 0 is a reported 0.
        let (_, known, ..) = norm(
            json!({"prompt_tokens": 1, "completion_tokens": 1, "prompt_tokens_details": {"cached_tokens": 0}}),
        );
        assert!(known.cache_read);
    }

    #[test]
    fn input_and_output_are_tracked_separately_and_derived_from_the_total() {
        // Prompt and cache known, completion missing: the share can still be computed.
        let (usage, known, _, _) = norm(json!({
            "prompt_tokens": 1000, "prompt_tokens_details": {"cached_tokens": 800}}));
        assert_eq!(usage.input, 200);
        assert_eq!((known.input, known.output, known.cache_read), (true, false, true));
        // With total_tokens the missing part is its difference.
        let (usage, known, _, total) = norm(json!({"prompt_tokens": 1000, "total_tokens": 1030}));
        assert_eq!((usage.output, known.output, total), (30, true, Some(1030)));
        let (usage, known, ..) = norm(json!({"completion_tokens": 30, "total_tokens": 1030}));
        assert_eq!((usage.input, known.input), (1000, true));
        // Only a total: the parts stay unknown, the total is kept for the budget.
        let (_, known, _, total) = norm(json!({"total_tokens": 77}));
        assert_eq!((known, total), (UsageKnown::NONE, Some(77)));
    }

    #[test]
    fn a_total_below_the_known_part_does_not_make_the_other_part_a_known_zero() {
        // total 50 < prompt 100: the completion share cannot be derived, it stays unknown.
        let (usage, known, _, total) = norm(json!({"prompt_tokens": 100, "total_tokens": 50}));
        assert_eq!((usage.output, known.output, total), (0, false, Some(50)));
        let (usage, known, _, total) = norm(json!({"completion_tokens": 100, "total_tokens": 50}));
        assert_eq!((usage.input, known.input, total), (0, false, Some(50)));
    }

    #[test]
    fn inconsistent_counts_never_underflow() {
        let (usage, ..) = norm(json!({"prompt_tokens": 5, "completion_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": 9, "cache_write_tokens": 9}}));
        assert_eq!(usage.input, 0);
        // A negative or fractional cost is no cost.
        assert_eq!(norm(json!({"cost": -1.0})).2, None);
    }

    #[test]
    fn openai_prices_apply_only_to_the_real_api() {
        let usage = Usage { input: 1_000_000, output: 1_000_000, cache_read: 1_000_000, cache_write: 0 };
        assert_eq!(openai_cost_usd("gpt-4o-mini", &usage), Some(0.15 + 0.075 + 0.60));
        let real = OpenAi::new(OpenAiFlavor::OpenAi, OPENAI_BASE_URL.into(), None);
        let local = OpenAi::new(OpenAiFlavor::OpenAi, "http://127.0.0.1:1/v1".into(), None);
        let router = OpenAi::new(OpenAiFlavor::OpenRouter, OPENROUTER_BASE_URL.into(), None);
        assert!(real.price("gpt-4o-mini", &usage).is_some());
        assert_eq!(local.price("gpt-4o-mini", &usage), None);
        assert_eq!(router.price("gpt-4o-mini", &usage), None);
        assert_eq!(real.price("claude-haiku-5-5", &usage), None);
    }

    fn req(model: &str, effort: Option<&str>, max_tokens: u32) -> Request {
        Request {
            model: model.into(),
            system: vec![],
            tool: crate::Tool { name: "codemode".into(), description: "d".into(), input_schema: json!({}) },
            messages: vec![],
            max_tokens,
            effort: effort.map(Into::into),
            token_allowance: None,
        }
    }

    fn body(flavor: OpenAiFlavor, model: &str, effort: &str, max: u32) -> Value {
        serde_json::from_slice(&build_body(&req(model, Some(effort), max), flavor)).unwrap()
    }

    #[test]
    fn effort_maps_per_flavor() {
        assert_eq!(body(OpenAiFlavor::OpenAi, "o3", "low", 7)["reasoning_effort"], "low");
        assert_eq!(body(OpenAiFlavor::OpenAi, "gpt-5", "max", 7)["reasoning_effort"], "high");
        assert_eq!(body(OpenAiFlavor::OpenAi, "o3", "low", 7)["max_completion_tokens"], 7);
        assert_eq!(body(OpenAiFlavor::OpenRouter, "v/m", "xhigh", 7)["reasoning"]["effort"], "xhigh");
        assert_eq!(body(OpenAiFlavor::OpenRouter, "v/m", "max", 7)["reasoning"]["effort"], "xhigh");
        assert_eq!(body(OpenAiFlavor::OpenRouter, "v/m", "medium", 7)["max_tokens"], 7);
        let plain = body(OpenAiFlavor::Compatible, "m", "high", 7);
        assert!(plain.get("reasoning").is_none() && plain.get("reasoning_effort").is_none());
    }

    #[test]
    fn non_reasoning_openai_models_get_no_reasoning_parameter() {
        for model in ["gpt-4o", "gpt-4o-mini", "gpt-4.1"] {
            let b = body(OpenAiFlavor::OpenAi, model, "high", 7);
            assert!(b.get("reasoning_effort").is_none(), "{model}");
        }
    }

    #[test]
    fn the_completion_limit_is_capped_to_what_the_model_accepts() {
        // The default model.max_tokens is 32000; gpt-4o and gpt-4o-mini take at most 16384.
        assert_eq!(body(OpenAiFlavor::OpenAi, "gpt-4o-mini", "low", 32_000)["max_completion_tokens"], 16_384);
        assert_eq!(body(OpenAiFlavor::OpenAi, "gpt-4o", "low", 32_000)["max_completion_tokens"], 16_384);
        assert_eq!(body(OpenAiFlavor::OpenAi, "gpt-4.1", "low", 32_000)["max_completion_tokens"], 32_000);
        assert_eq!(body(OpenAiFlavor::OpenAi, "gpt-4o", "low", 1000)["max_completion_tokens"], 1000);
        // Other servers get what was asked for.
        assert_eq!(body(OpenAiFlavor::OpenRouter, "openai/gpt-4o", "low", 32_000)["max_tokens"], 32_000);
        assert_eq!(body(OpenAiFlavor::OpenAi, "o3", "low", 32_000)["max_completion_tokens"], 32_000);
    }

    #[test]
    fn reasoning_details_are_replayed_in_order_and_unmodified() {
        let details = json!([
            {"type": "reasoning.text", "text": "first", "signature": "sig1", "index": 0, "format": "x"},
            {"type": "reasoning.encrypted", "data": "AAAA", "index": 1}
        ]);
        let mut r = req("v/m", None, 5);
        r.messages = vec![crate::Message::Assistant {
            blocks: vec![
                json!({"type": "reasoning_details", "details": details}),
                json!({"type": "tool_use", "id": "c1", "name": "codemode", "input": {}}),
            ],
        }];
        let b: Value = serde_json::from_slice(&build_body(&r, OpenAiFlavor::OpenRouter)).unwrap();
        assert_eq!(b["messages"][0]["reasoning_details"], details);
        assert_eq!(b["messages"][0]["tool_calls"][0]["id"], "c1");
    }
}
