//! OpenAI-compatible Chat Completions client (blocking, streaming): OpenAI, OpenRouter and
//! local servers (llama.cpp, vLLM, Ollama's `/v1`).
//!
//! The agent loop keeps its history as Anthropic-shaped content blocks (`text`, `tool_use`).
//! This client builds the same blocks from the stream and converts them back to
//! `assistant.tool_calls` and `tool` messages on every request. The conversion is a pure
//! function of the history, so each request starts with the bytes of the previous one
//! (OpenAI-style caching matches prefixes automatically; there are no breakpoints to place and
//! nothing is padded to reach a cache threshold).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::assemble::merge_extra;
use crate::assemble::{assemble, Ambiguity, Fragment, Scan};
use crate::error::LlmError;
use crate::http::{
    cut_off_text, error_secrets, error_text, known_reason, new_agent, path_forms, read_error_body,
    redact_secrets, safe_url, secret_forms, with_retries, Call, Chunks, ErrorBody, Failure, Sink, Tail, Wait,
};
use crate::sse::SseParser;
use crate::strict;
use crate::{
    Attempt, Billing, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage,
    UsageKnown,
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
        Self::with_agent(flavor, base_url, key, new_agent(true))
    }

    /// Connect directly to a local server without consulting the configured proxy.
    pub fn new_without_proxy(flavor: OpenAiFlavor, base_url: String, key: Option<String>) -> Self {
        Self::with_agent(flavor, base_url, key, new_agent(false))
    }

    fn with_agent(flavor: OpenAiFlavor, base_url: String, key: Option<String>, agent: ureq::Agent) -> Self {
        let base = base_url.trim_end_matches('/');
        // A blank key is no key, as for a variable that is set to nothing.
        let key = key.filter(|k| !k.trim().is_empty());
        Self {
            agent,
            url: format!("{base}/chat/completions"),
            refused: key.as_deref().and_then(|k| ader_credentials::check_key("the API key", k).err()),
            secrets: [key.as_deref().map(secret_forms).unwrap_or_default(), path_forms(base)].concat(),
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

    fn attempt(
        &self,
        body: &[u8],
        tool: &str,
        cancel: &AtomicBool,
        sink: &mut Sink<'_>,
    ) -> Result<Response, Failure> {
        let mut headers =
            vec![("content-type", "application/json".to_owned()), ("accept", "text/event-stream".to_owned())];
        if let Some(key) = &self.key {
            headers.push(("authorization", format!("Bearer {key}")));
        }
        let (provider, var, own) = match self.flavor {
            OpenAiFlavor::OpenAi => ("openai", "OPENAI_BASE_URL", OPENAI_BASE_URL),
            OpenAiFlavor::OpenRouter => ("openrouter", "OPENROUTER_BASE_URL", OPENROUTER_BASE_URL),
            OpenAiFlavor::Compatible => ("openai-compat", "OPENAI_COMPAT_BASE_URL", ""),
        };
        let call = Call {
            agent: self.agent.clone(),
            url: self.url.clone(),
            headers,
            body: body.to_vec(),
            provider,
            base_var: (self.url.strip_suffix("/chat/completions") != Some(own)).then_some(var),
        };
        let secrets = error_secrets(&self.secrets);
        let chunks = Chunks::open(call, cancel, &|status, raw, retry_after, complete, json_type| {
            http_error(status, raw, retry_after, complete, json_type, &secrets)
        })?;
        read_stream(&chunks, cancel, sink, &self.ids, tool).map_err(|e| chunks.explain(e).into())
    }
}

impl Provider for OpenAi {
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
        let body = build_body(req, self.flavor);
        for message in &req.messages {
            if let Message::Assistant { blocks } = message {
                for id in blocks.iter().filter_map(|b| b.get("id").and_then(Value::as_str)) {
                    self.ids.note(id);
                }
            }
        }
        let mut sink = Sink { f: on_event, on_attempt, count: 0, answer_began: false };
        // A server can echo the request headers in an error body or an error event.
        with_retries(self.backoff, cancel, &mut sink, req.token_allowance, |sink| {
            self.attempt(&body, &req.tool.name, cancel, sink)
        })
        .map_err(|e| {
            let key = match self.flavor {
                OpenAiFlavor::OpenAi => "OPENAI_API_KEY",
                OpenAiFlavor::OpenRouter => "OPENROUTER_API_KEY",
                OpenAiFlavor::Compatible => "OPENAI_COMPAT_API_KEY",
            };
            e.redact(&|text| redact_secrets(text, &error_secrets(&self.secrets))).with_advice(
                key,
                self.key.is_some(),
                &req.model,
            )
        })
    }

    fn answer_limit(&self, model: &str, wanted: u32) -> u32 {
        answer_limit(self.flavor, model, wanted)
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

/// The configured limit is a default for Anthropic's models; OpenAI rejects more than a model allows.
fn answer_limit(flavor: OpenAiFlavor, model: &str, wanted: u32) -> u32 {
    let cap = (flavor == OpenAiFlavor::OpenAi).then(|| openai_completion_cap(model)).flatten();
    cap.map_or(wanted, |cap| cap.min(wanted))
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
fn http_error(
    status: u16,
    raw: &[u8],
    retry_after: Option<Duration>,
    complete: bool,
    json_type: bool,
    secrets: &[String],
) -> LlmError {
    // The usage may be in the part that was not read: see the Anthropic provider.
    if !complete {
        return classify(status, "unknown", None, cut_off_text(status), retry_after)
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
    if unreadable {
        return error.with_billing(Billing::unknown());
    }
    // Every place counts (the outer usage, the one inside the error, Groq's), the larger figure of each field.
    let mut usage = UsageBook::default();
    for u in parsed.iter().flat_map(usages_of).filter(|u| !u.is_null()) {
        if usage.take(u).is_err() {
            return error.with_billing(Billing::unknown());
        }
    }
    match usage.merged() {
        Ok(Some(u)) => error.with_billing(normalize_usage(u).billing()),
        Ok(None) => error,
        Err(()) => error.with_billing(Billing::unknown()),
    }
}

/// A chunk whose choices carry no content: no delta, or one with nothing in it but a role (Azure's content-filter
/// results and offsets, and the `finish_reason` of a blocked answer, come in chunks of this kind).
fn annotation_only(chunk: &Value) -> bool {
    let empty = |v: &Value| match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    chunk.get("choices").and_then(Value::as_array).is_some_and(|choices| {
        choices.iter().all(|c| match c.get("delta") {
            None | Some(Value::Null) => true,
            Some(Value::Object(d)) => d.iter().all(|(k, v)| k == "role" || empty(v)),
            Some(_) => false,
        })
    })
}

/// Every place a usage can be in a chunk or an error body: the outer one, the one inside the error, Groq's, and the
/// one of each choice.
fn usages_of(v: &Value) -> impl Iterator<Item = &Value> {
    let in_choices = v.get("choices").and_then(Value::as_array).into_iter().flatten().map(|c| c.get("usage"));
    [v.get("usage"), v.pointer("/error/usage"), v.pointer("/x_groq/usage")]
        .into_iter()
        .chain(in_choices)
        .flatten()
}

/// The usage objects of one response, merged by the larger figure of each field. What cannot be taken as it is makes
/// the bill unknown: an object that is not valid, and two spellings of one count that disagree once merged (across
/// the outer usage, the one inside the error and Groq's).
#[derive(Default)]
struct UsageBook(Option<Value>);

impl UsageBook {
    fn take(&mut self, u: &Value) -> Result<(), ()> {
        if usage_malformed(u) {
            return Err(());
        }
        merge_usage(self.0.get_or_insert_with(|| json!({})), u);
        Ok(())
    }

    fn merged(&self) -> Result<Option<&Value>, ()> {
        match &self.0 {
            Some(v) if usage_malformed(v) => Err(()),
            other => Ok(other.as_ref()),
        }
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
        503 | 529 => LlmError::Overloaded { status },
        422 => LlmError::InvalidRequest(message),
        _ => LlmError::from_api(status, kind, None, message, retry_after),
    }
}

fn read_stream(
    chunks: &Chunks,
    cancel: &AtomicBool,
    sink: &mut Sink<'_>,
    ids: &IdBook,
    tool: &str,
) -> Result<Response, LlmError> {
    let mut parser = SseParser::default();
    let mut acc = Accumulator { tool: tool.to_owned(), ..Accumulator::default() };
    // Set when the stream has ended (`[DONE]`, or a last error event): the rest is read through the same parser,
    // whatever the read boundaries, but only within the tail's bound.
    let mut tail: Option<Tail> = None;
    loop {
        let chunk = match chunks.next_bounded(cancel, &mut tail) {
            Ok(Wait::Bytes(c)) => c,
            Ok(Wait::End | Wait::Timeout) => return acc.end_of_stream(parser.unfinished(), ids),
            // A transport error at any point: the rest of the stream, usage included, was never seen.
            Err(e) => return Err(acc.fail(e, false)),
        };
        parser.push(&chunk);
        loop {
            let data = match parser.next_event() {
                Ok(Some(d)) => d,
                Ok(None) => break,
                Err(m) => {
                    acc.bad(&m);
                    return Err(acc.fail(LlmError::Stream(m), false));
                }
            };
            if cancel.load(Ordering::Relaxed) {
                return Err(acc.fail(LlmError::Cancelled, false));
            }
            if let Err(e) = acc.handle(&data, sink) {
                return Err(acc.fail(e, false));
            }
            if tail.is_none() && acc.ended() {
                tail = Some(Tail::start(&mut parser));
            }
        }
    }
}

/// Builds the response from stream chunks.
#[derive(Default)]
struct Accumulator {
    /// The id of the completion, as the first chunk that carried content gave it (an empty one included).
    id: Option<String>,
    model: String,
    text: String,
    refusal: String,
    /// Every `tool_calls` entry as received; [`assemble`] makes the calls of it when the stream has ended.
    fragments: Vec<Fragment>,
    /// Where the arguments of the calls that carry neither id nor index stand: a name that arrives while
    /// one is still open continues it and is announced once.
    keyless: Scan,
    /// LM Studio can stream the single advertised tool's name in pieces before its arguments.
    tool: String,
    name_prefixes: HashMap<u64, String>,
    announced: HashSet<(Option<u64>, Option<String>)>,
    /// Nonempty reasoning text arrived (DeepSeek's `reasoning_content`, OpenRouter's `reasoning`): output
    /// that bills, whose text is never kept.
    reasoned: bool,
    /// A second, different `finish_reason`. The turn fails at the end of the stream, after the usage.
    finish_conflict: Option<String>,
    /// OpenRouter's opaque reasoning blocks, in the order received.
    reasoning_details: Vec<Value>,
    finish: Option<String>,
    usage: Option<Value>,
    /// The server used the deprecated `function_call`. The turn fails, but only once the stream is
    /// read to its end, so that the usage chunk after it is still booked.
    legacy_call: bool,
    /// A `tool_calls` value that is not an array arrived: output of some kind, in a shape that
    /// cannot be read. It counts as output for billing and retry, and fails the turn.
    unreadable: bool,
    /// The server contradicted itself in a way that makes the turn unusable (two entries for the
    /// one choice in one chunk). The turn fails at the end of the stream, after the usage.
    contradiction: Option<String>,
    /// `[DONE]` came: nothing may follow it.
    done: bool,
    /// An `error` event, kept until the stream ends: it is the end of the stream only if it is the last event.
    error_event: Option<LlmError>,
    /// Something in the turn is malformed (an event that is not strict JSON, a field of the wrong type, a usage
    /// that cannot be taken as it is, an event cut off at the end). The turn fails at once and what it billed
    /// is unknown: a known number that might be lower than the truth is never booked.
    malformed: Option<String>,
    /// DeepSeek's `reasoning_content`, kept to be sent back with the assistant message (an empty one too).
    reasoning_content: Option<String>,
    /// vLLM's `reasoning` (the renamed `reasoning_content`), and OpenRouter's reasoning summary: kept apart from
    /// `reasoning_content` and sent back under its own name.
    reasoning: String,
    /// `extra_content` of the message (Gemini's thought signatures), kept verbatim.
    extra_content: Option<Value>,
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
            && self.fragments.is_empty()
            && self.reasoning_details.is_empty()
            && !self.reasoned
            && !self.legacy_call
            && !self.unreadable
            && self.finish.is_none())
    }

    /// What a failed call billed, decided in this one place (Rule C). The bill is known only if the stream ended
    /// cleanly (`clean`: its terminal event, then the end of the body) and every usage it carried is valid and
    /// agrees; then it is the merged usage, or unknown when output was streamed and no usage came (a call that
    /// broke off before its usage was billed in an amount nobody knows). A stream that was not clean, or holds
    /// anything malformed, is an unknown bill, whatever was received before: nothing recorded yet is no proof of zero.
    fn fail(&self, e: LlmError, clean: bool) -> LlmError {
        let broken = !clean || self.malformed.is_some() || self.usage.as_ref().is_some_and(usage_malformed);
        if broken {
            // The request was sent and the answer began (HTTP 200): what is missing may have held the usage.
            return e.with_billing(Billing::unknown());
        }
        match self.billing() {
            Some(b) => e.with_billing(b),
            None if self.has_output() => e.with_billing(Billing::unknown()),
            None => e,
        }
    }

    /// `[DONE]` came, or an `error` event: the stream is over unless more arrives.
    fn ended(&self) -> bool {
        self.done || self.error_event.is_some()
    }

    /// The body ended. Clean means a terminal event came (`[DONE]`, or a finish chunk, or an `error` event that
    /// is the last event) and nothing is cut off; anything else is an unknown bill.
    fn end_of_stream(mut self, cut_off: bool, ids: &IdBook) -> Result<Response, LlmError> {
        if cut_off {
            self.bad("the stream ended inside an event");
            return Err(self.fail(LlmError::Stream("the stream ended inside an event".into()), false));
        }
        if let Some(e) = self.error_event.take() {
            return Err(self.fail(e, true));
        }
        if !self.done && self.finish.is_none() {
            return Err(self.fail(LlmError::Stream("connection closed before finish_reason".into()), false));
        }
        self.finish(ids)
    }

    fn handle(&mut self, data: &str, sink: &mut Sink<'_>) -> Result<(), LlmError> {
        // `[DONE]` may follow an error event (OpenRouter sends it so) and nothing else may.
        let end_marker = data.trim() == "[DONE]";
        if self.done || (self.error_event.is_some() && !end_marker) {
            self.bad("an event after the end of the stream");
            return Err(LlmError::Stream("an event came after the end of the stream".into()));
        }
        if end_marker {
            self.done = true;
            return Ok(());
        }
        let chunk: Value = match strict::parse_str(data) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                self.bad("an event that is not a JSON object");
                return Err(LlmError::Stream("malformed stream chunk: not a JSON object".into()));
            }
            Err(e) => {
                let why = format!("malformed stream chunk: {e}");
                self.bad(&why);
                return Err(LlmError::Stream(why));
            }
        };
        match chunk.get("id") {
            None => {}
            // Azure's asynchronous content-filter annotations carry an empty id and no content: metadata of the
            // completion, not another one.
            Some(Value::String(id)) if id.is_empty() && annotation_only(&chunk) => {}
            Some(Value::String(id)) => match &self.id {
                None => self.id = Some(id.clone()),
                // Two completions in one stream: what they carry (a call's arguments, say) cannot be told apart.
                Some(first) if first != id => self.bad("a chunk of another completion (a different `id`)"),
                Some(_) => {}
            },
            Some(_) => self.bad("a completion id that is not a string"),
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str).filter(|_| self.model.is_empty()) {
            self.model = model.to_owned();
        }
        // Before the error: a chunk can carry both, and the usage was billed. The usage beside the error counts
        // too, whichever of the places holds it (Groq's is under `x_groq`).
        for u in usages_of(&chunk).filter(|u| !u.is_null()) {
            if usage_malformed(u) {
                self.bad("a usage object that cannot be taken as it is");
            } else {
                merge_usage(self.usage.get_or_insert_with(|| json!({})), u);
            }
        }
        // Everything the chunk shows (output, finish_reason, usage) is booked before an error in it is
        // classified: an error in the event of the finish_reason is not a call that can be repeated.
        let _ = self.take_choice(&chunk, sink);
        // A signature, or a reasoning that is still empty, is no output that forbids a retry, but it is part of an answer.
        sink.answer_began |=
            self.has_output() || self.extra_content.is_some() || self.reasoning_content.is_some();
        if let Some(why) = &self.malformed {
            return Err(LlmError::Stream(format!("malformed stream chunk: {why}")));
        }
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            self.error_event = Some(self.stream_error(err, sink));
        }
        Ok(())
    }

    fn take_choice(&mut self, chunk: &Value, sink: &mut Sink<'_>) -> Result<(), LlmError> {
        let choices = match chunk.get("choices") {
            None | Some(Value::Null) => return Ok(()),
            Some(Value::Array(c)) => c,
            Some(_) => {
                self.bad("`choices` is not an array");
                return Ok(());
            }
        };
        // One completion is requested, so only choice 0 is read (the others are another completion that
        // nothing asked for). Two entries for it in one chunk contradict each other: each is read, in
        // order, so what they carry is booked, and the turn fails at its end.
        let mut entries = 0;
        for choice in choices {
            let index = match choice.get("index") {
                None | Some(Value::Null) => Some(0),
                Some(v) => v.as_u64(),
            };
            if index.is_none() || !choice.is_object() {
                self.bad("a choice with an index that is not a whole number");
                continue;
            }
            if index == Some(0) {
                entries += 1;
                self.take_entry(choice, sink);
            }
        }
        if entries > 1 {
            self.contradiction
                .get_or_insert_with(|| "the server sent two entries for one choice in one chunk".into());
        }
        Ok(())
    }

    /// The text of a delta field: absent or null is nothing, anything but a string is malformed.
    fn text_of<'a>(&mut self, delta: &'a Value, field: &str) -> Option<&'a str> {
        match delta.get(field) {
            None | Some(Value::Null) => None,
            Some(Value::String(t)) => Some(t.as_str()),
            Some(_) => {
                self.bad(&format!("`{field}` is not a string"));
                None
            }
        }
    }

    fn take_entry(&mut self, choice: &Value, sink: &mut Sink<'_>) {
        match choice.get("delta") {
            None | Some(Value::Null) => {}
            Some(delta) if !delta.is_object() => self.bad("`delta` is not an object"),
            Some(delta) => {
                if let Some(t) = self.text_of(delta, "content").filter(|t| !t.is_empty()) {
                    self.text.push_str(t);
                    sink.emit(StreamEvent::TextDelta(t));
                }
                if let Some(t) = self.text_of(delta, "refusal").filter(|t| !t.is_empty()) {
                    self.refusal.push_str(t);
                    sink.emit(StreamEvent::TextDelta(t));
                }
                if delta.get("function_call").is_some_and(|f| !f.is_null()) {
                    self.legacy_call = true;
                }
                if let Some(t) = self.text_of(delta, "reasoning").filter(|t| !t.is_empty()) {
                    self.reasoned = true;
                    self.reasoning.push_str(t);
                }
                if let Some(t) = self.text_of(delta, "reasoning_content") {
                    self.reasoned |= !t.is_empty();
                    self.reasoning_content.get_or_insert_with(String::new).push_str(t);
                }
                if let Some(extra) = delta.get("extra_content").filter(|e| !e.is_null()) {
                    if merge_extra(&mut self.extra_content, extra).is_err() {
                        self.contradiction.get_or_insert_with(|| {
                            "the server sent two different extra_content values".into()
                        });
                    }
                }
                match delta.get("reasoning_details") {
                    None | Some(Value::Null) => {}
                    Some(Value::Array(details)) => {
                        for d in details {
                            self.reasoning_detail(d);
                        }
                    }
                    Some(_) => self.bad("`reasoning_details` is not an array"),
                }
                match delta.get("tool_calls") {
                    None | Some(Value::Null) => {}
                    Some(Value::Array(fragments)) => {
                        for f in fragments {
                            self.fragment(f, sink);
                        }
                    }
                    Some(_) => {
                        self.unreadable = true;
                        self.bad("`tool_calls` is not an array");
                    }
                }
            }
        }
        match choice.get("finish_reason") {
            None | Some(Value::Null) => {}
            Some(Value::String(reason)) => {
                // Together's `eos` is the end of the turn, as `stop` is.
                let reason = &if reason == "eos" { "stop".to_owned() } else { reason.clone() };
                // A later chunk must not turn a cut-off or failed turn into a successful one; the stream is
                // read on, for its usage.
                match &self.finish {
                    Some(first) if first != reason => {
                        self.finish_conflict.get_or_insert_with(|| {
                            format!(
                                "conflicting finish_reason: `{}`, then `{}`",
                                known_reason(first),
                                known_reason(reason)
                            )
                        });
                    }
                    _ => self.finish = Some(reason.clone()),
                }
            }
            Some(_) => self.bad("`finish_reason` is not a string"),
        }
    }

    /// The turn is malformed; the first reason is kept.
    fn bad(&mut self, what: &str) {
        self.malformed.get_or_insert_with(|| what.to_owned());
    }

    /// OpenRouter streams a reasoning block as deltas. As draht merges them: only the delta right after an entry of
    /// the same kind (`reasoning.text` or `reasoning.summary`) and index (an absent index fits any) continues it;
    /// anything else, an encrypted entry included, is an entry of its own, and the order is kept. A text that is null
    /// or absent adds nothing and never replaces what came before; the first signature stays; a missing id, format or
    /// index is filled in. OpenRouter wants the blocks back as they were sent, so no other field is touched.
    fn reasoning_detail(&mut self, d: &Value) {
        let Some(new) = d.as_object() else {
            self.reasoning_details.push(d.clone());
            return;
        };
        let kind = new.get("type").and_then(Value::as_str);
        let last = self.reasoning_details.last_mut().and_then(Value::as_object_mut);
        let normalised;
        let Some(old) = last.filter(|old| {
            matches!(kind, Some("reasoning.text" | "reasoning.summary"))
                && old.get("type").and_then(Value::as_str) == kind
                && match (old.get("index"), new.get("index")) {
                    (Some(a), Some(b)) if !a.is_null() && !b.is_null() => a == b,
                    _ => true,
                }
        }) else {
            // A signature with no text, standing alone, has an empty text (draht normalises it so).
            let signed = kind == Some("reasoning.text")
                && new.get("text").is_none_or(Value::is_null)
                && new.get("signature").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
            normalised = signed.then(|| {
                let mut with_text = new.clone();
                with_text.insert("text".to_owned(), Value::String(String::new()));
                Value::Object(with_text)
            });
            self.reasoning_details.push(normalised.unwrap_or_else(|| d.clone()));
            return;
        };
        let field = if kind == Some("reasoning.text") { "text" } else { "summary" };
        if let Some(Value::String(more)) = new.get(field) {
            match old.get_mut(field) {
                Some(Value::String(text)) => text.push_str(more),
                _ => {
                    old.insert(field.to_owned(), Value::String(more.clone()));
                }
            }
        }
        for (k, v) in new {
            let empty = |v: Option<&Value>| match v {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.is_empty(),
                Some(_) => false,
            };
            if k != field && !v.is_null() && empty(old.get(k)) {
                old.insert(k.clone(), v.clone());
            }
        }
    }

    /// Records one `tool_calls` entry as it came; which call it belongs to is decided at the end. No field is
    /// dropped on the way: one of the wrong type makes the turn malformed.
    fn fragment(&mut self, f: &Value, sink: &mut Sink<'_>) {
        // An empty placeholder after finish carries no call. A key, even alone, still counts.
        if self.finish.is_some() && f.as_object().is_some_and(Map::is_empty) {
            return;
        }
        if !f.is_object() {
            self.bad("a tool call that is not an object");
            return;
        }
        let index = match f.get("index") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let n = v.as_u64();
                if n.is_none() {
                    self.bad("a tool call index that is not a whole number");
                }
                n
            }
        };
        let id = match f.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()).filter(|s| !s.is_empty()),
            Some(_) => {
                self.bad("a tool call id that is not a string");
                None
            }
        };
        let function = match f.get("function") {
            None | Some(Value::Null) => None,
            Some(v) if v.is_object() => Some(v),
            Some(_) => {
                self.bad("a tool call `function` that is not an object");
                None
            }
        };
        let mut name = match function.and_then(|x| x.get("name")) {
            None | Some(Value::Null) => None,
            Some(Value::String(n)) => Some(n.clone()).filter(|n| !n.is_empty()),
            Some(_) => {
                self.bad("a tool call name that is not a string");
                None
            }
        };
        // A few servers send the finished arguments as an object, not as JSON text.
        let (args, args_present) = match function.and_then(|x| x.get("arguments")) {
            None | Some(Value::Null) => (String::new(), false),
            Some(Value::String(s)) => (s.clone(), true),
            Some(o @ Value::Object(_)) => (o.to_string(), true),
            Some(_) => {
                self.bad("tool call arguments that are neither text nor an object");
                (String::new(), true)
            }
        };
        // Only function calls exist here: a `custom` call, or any other type, is not one this client can run.
        match f.get("type") {
            None | Some(Value::Null) => {}
            Some(Value::String(t)) if t == "function" => {}
            Some(_) => self.bad("a tool call whose type is not `function`"),
        }
        let extra = f.get("extra_content").filter(|e| !e.is_null()).cloned();
        // Only a fixed index can identify a split name. Keep the fragments for id checks,
        // but announce the name just once, when it exactly matches the offered function.
        if let Some(i) = index.filter(|_| !self.announced.contains(&(index, None))) {
            if let Some(mut prefix) = self.name_prefixes.remove(&i) {
                prefix.push_str(name.as_deref().unwrap_or_default());
                if !self.tool.starts_with(&prefix) || (!args.is_empty() && prefix != self.tool) {
                    self.contradiction = Some("conflicting tool call name fragments".into());
                }
                name = Some(prefix);
            }
            if args.is_empty() && name.as_ref().is_some_and(|n| n != &self.tool && self.tool.starts_with(n)) {
                self.name_prefixes.insert(i, name.take().unwrap());
            }
        }
        if let Some(name) = &name {
            let first = if index.is_some() || id.is_some() {
                self.announced.insert((index, if index.is_some() { None } else { id.clone() }))
            } else {
                self.keyless.idle()
            };
            if first {
                sink.emit(StreamEvent::ToolUseStart { name });
            }
        }
        if index.is_none() && id.is_none() {
            if name.is_some() && self.keyless.idle() {
                self.keyless = Scan::default();
            }
            self.keyless.feed(&args);
        }
        if !args.is_empty() {
            sink.emit(StreamEvent::ToolInputDelta(&args));
        }
        self.fragments.push(Fragment {
            index,
            id,
            name,
            args,
            args_present,
            extra,
            after_finish: self.finish.is_some(),
        });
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
        self.build(ids).map_err(|e| {
            let e = self.fail(e, true);
            // A stream that reported no usage at all billed an amount nobody knows, not nothing.
            if e.billing().is_none() {
                e.with_billing(Billing::unknown())
            } else {
                e
            }
        })
    }

    fn build(&mut self, ids: &IdBook) -> Result<Response, LlmError> {
        if self.usage.as_ref().is_some_and(usage_malformed) {
            return Err(LlmError::Stream("the usage objects of the stream disagree".into()));
        }
        if self.legacy_call {
            return Err(LlmError::Stream(
                "the server sent the deprecated `function_call` instead of `tool_calls`; it is not supported"
                    .into(),
            ));
        }
        if let Some(conflict) = self.finish_conflict.take() {
            return Err(LlmError::Stream(conflict));
        }
        if let Some(contradiction) = self.contradiction.take() {
            return Err(LlmError::Stream(contradiction));
        }
        let Some(finish) = self.finish.clone() else {
            return Err(LlmError::Stream("stream ended without finish_reason".into()));
        };
        let refused = finish == "content_filter" || !self.refusal.is_empty();
        let cut_off = "max_tokens reached in a turn with a tool call; its input may be truncated";
        let assembled = match assemble(&self.fragments) {
            // The turn ended before a call had its name. No call of such a turn is run anyway.
            Err(Ambiguity::Nameless) if refused => Vec::new(),
            Err(Ambiguity::Nameless) if finish == "length" => {
                return Err(LlmError::ToolInput(cut_off.into()))
            }
            calls => calls.map_err(|a| LlmError::Stream(a.to_string()))?,
        };
        // Supplied ids first, so that a made-up id cannot repeat one that comes later.
        for id in assembled.iter().filter_map(|c| c.id.as_deref()) {
            ids.note(id);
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
            _ if !assembled.is_empty() => {
                return Err(LlmError::Stream(format!(
                    "unknown finish_reason `{}` in a turn with tool calls",
                    known_reason(&finish)
                )))
            }
            other => StopReason::Other(known_reason(other)),
        };
        let stop_reason = if refused { StopReason::Refusal } else { stop_reason };
        self.text.push_str(&self.refusal);
        let mut blocks = Vec::new();
        if !self.reasoning_details.is_empty() {
            blocks.push(json!({"type": "reasoning_details", "details": self.reasoning_details}));
        }
        if let Some(text) = self.reasoning_content.take() {
            blocks.push(json!({"type": "reasoning_content", "text": text}));
        }
        // Kept whether or not it is replayed (see [`assistant_message`]): the credential scan on arrival reads it.
        if !self.reasoning.is_empty() {
            blocks.push(json!({"type": "reasoning", "text": std::mem::take(&mut self.reasoning)}));
        }
        if let Some(extra) = self.extra_content.take() {
            blocks.push(json!({"type": "extra_content", "value": extra}));
        }
        if !self.text.is_empty() {
            blocks.push(json!({"type": "text", "text": self.text}));
        }
        let mut tool_uses = Vec::new();
        // A refusal can cut a call off mid-input and the partial output is to be discarded.
        for call in assembled.iter().filter(|_| !refused) {
            let id = call.id.clone().unwrap_or_else(|| ids.fresh());
            let (input, invalid) = match parse_input(&call.args) {
                Ok(v) => (v, None),
                // The block is replayed in the next request, so it needs a valid input.
                Err(reason) => {
                    (Value::Object(Map::new()), Some(format!("{reason}; raw input: {}", call.args)))
                }
            };
            let mut block = json!({"type": "tool_use", "id": id, "name": call.name, "input": input});
            if let Some(extra) = &call.extra {
                block["extra_content"] = extra.clone();
            }
            blocks.push(block);
            tool_uses.push(ToolUse { id, name: call.name.clone(), input, invalid });
        }
        // A turn runs all its calls or none: when one has arguments that are not one strict JSON object,
        // the others are not run either (a script may depend on the one that failed). Each gets an error
        // result, so the model can try again.
        if tool_uses.iter().any(|t| t.invalid.is_some()) {
            for t in tool_uses.iter_mut().filter(|t| t.invalid.is_none()) {
                t.invalid = Some("not run: a call in this turn had invalid arguments".to_owned());
            }
        }
        // Truncation can still yield valid-looking JSON, so a cut-off turn never yields tools.
        if stop_reason == StopReason::MaxTokens && !tool_uses.is_empty() {
            return Err(LlmError::ToolInput(cut_off.into()));
        }
        let billing = self.billing().unwrap_or(Billing {
            usage: Usage::default(),
            known: UsageKnown::NONE,
            reported_cost_usd: None,
            total_tokens: None,
            cache_write_5m: 0,
        });
        Ok(Response {
            id: self.id.take().unwrap_or_default(),
            model: std::mem::take(&mut self.model),
            blocks,
            text: std::mem::take(&mut self.text),
            tool_uses,
            stop_reason,
            usage: billing.usage,
            known: billing.known,
            reported_cost_usd: billing.reported_cost_usd,
            total_tokens: billing.total_tokens,
            cache_write_5m: 0,
            earlier_attempts: Vec::new(),
        })
    }
}

/// Fills `into` from `more`: nested objects are merged the same way, a field `more` lacks (or
/// sends as null) is kept, and of two numbers the larger is kept: the usage of a stream can arrive
/// in pieces, an interim count and then a final one, and what was billed is never less than any
/// count the server reported.
///
/// Every value is merged on its own: a count that is not a valid one (a fraction, a string, a
/// negative number) never replaces a valid count, so a bad `total_tokens` beside a good breakdown
/// loses neither. `money` fields (`cost`, `cost_details`) are valid as any finite number.
pub(crate) fn merge_usage(into: &mut Value, more: &Value) {
    merge_usage_at(into, more, false);
}

fn merge_usage_at(into: &mut Value, more: &Value, money: bool) {
    let valid = |v: &Value| match v {
        Value::Number(n) => n.as_u64().is_some() || (money && n.as_f64().is_some_and(f64::is_finite)),
        _ => false,
    };
    match (&mut *into, more) {
        // `is_byok`: a call that was on the caller's own key in any chunk is one.
        (Value::Bool(old), Value::Bool(new)) => *old |= *new,
        (Value::Object(into), Value::Object(more)) => {
            for (k, v) in more.iter().filter(|(_, v)| !v.is_null()) {
                match into.get_mut(k) {
                    Some(old) => merge_usage_at(old, v, money || k.starts_with("cost")),
                    None => {
                        into.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        // A valid value changes only to a larger valid one: whatever else arrives (an object, an array,
        // a string, a fraction, a negative number, a bool) is not a count and never lowers or replaces it.
        (old, new) if valid(old) => {
            let larger = match (old.as_u64(), new.as_u64()) {
                (Some(a), Some(b)) => valid(new) && b > a,
                _ => valid(new) && new.as_f64() > old.as_f64(),
            };
            if larger {
                *old = new.clone();
            }
        }
        // An object stays against anything that is not an object, unless it is empty (it holds nothing).
        (old, new) if old.as_object().is_some_and(|o| !o.is_empty()) && !new.is_object() => {}
        (old, new) if valid(new) || new.is_object() || valid(old) => *old = new.clone(),
        _ => {}
    }
}

fn parse_input(partial: &str) -> Result<Value, String> {
    match strict::parse_str(partial) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err("tool input is not a JSON object".into()),
        Err(e) => Err(format!("tool input is not valid JSON (read strictly): {e}")),
    }
}

/// Whether the cost fields of a usage cannot be taken as they are: a `cost` or an upstream cost that is not a
/// finite amount, an `is_byok` that is no boolean, `cost_details` that is no object.
pub(crate) fn money_malformed(o: &Map<String, Value>) -> bool {
    let bad_money = |v: Option<&Value>| {
        v.is_some_and(|v| !v.is_null() && !v.as_f64().is_some_and(|c| c.is_finite() && c >= 0.0))
    };
    if bad_money(o.get("cost")) || o.get("is_byok").is_some_and(|b| !b.is_null() && !b.is_boolean()) {
        return true;
    }
    match o.get("cost_details") {
        None | Some(Value::Null) => {}
        Some(Value::Object(d)) => {
            if [
                "upstream_inference_cost",
                "upstream_inference_prompt_cost",
                "upstream_inference_completions_cost",
            ]
            .iter()
            .any(|k| bad_money(d.get(*k)))
            {
                return true;
            }
        }
        Some(_) => return true,
    }
    false
}

/// The counts a usage is read by, wherever they stand in it (Chat Completions, OpenRouter, DeepSeek, LiteLLM, Azure,
/// Qwen and the Anthropic names). Each is a whole number or null; whatever else a server adds to its usage is not read,
/// and is ignored whatever its type.
const COUNT_NAMES: [&str; 22] = [
    "accepted_prediction_tokens",
    "audio_tokens",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "cache_write",
    "cache_write_tokens",
    "cached_tokens",
    "completion_tokens",
    "ephemeral_1h_input_tokens",
    "ephemeral_5m_input_tokens",
    "image_tokens",
    "input_tokens",
    "output_tokens",
    "prompt_cache_hit_tokens",
    "prompt_cache_miss_tokens",
    "prompt_tokens",
    "reasoning_tokens",
    "rejected_prediction_tokens",
    "text_tokens",
    "thinking_tokens",
    "total_tokens",
    "video_tokens",
];

/// Whether a recognised count anywhere in `v` is not a whole number. An object in a count field is no count: it is
/// malformed, never skipped, so that it cannot hide behind a valid number of another chunk.
pub(crate) fn counts_malformed(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.iter().any(|(k, v)| {
            if COUNT_NAMES.contains(&k.as_str()) {
                !v.is_null() && v.as_u64().is_none()
            } else {
                counts_malformed(v)
            }
        }),
        Value::Array(a) => a.iter().any(counts_malformed),
        _ => false,
    }
}

/// The details of the prompt side that are counts of tokens of it, and those of the completion side.
const PROMPT_DETAILS: [&str; 7] = [
    "audio_tokens",
    "cache_write",
    "cache_write_tokens",
    "cached_tokens",
    "image_tokens",
    "text_tokens",
    "video_tokens",
];
const COMPLETION_DETAILS: [&str; 7] = [
    "accepted_prediction_tokens",
    "audio_tokens",
    "image_tokens",
    "reasoning_tokens",
    "rejected_prediction_tokens",
    "text_tokens",
    "video_tokens",
];

/// Whether a usage cannot be taken as it is: not an object, a recognised count or the cost that is not a valid
/// number (a fraction, a string, a negative number, an object), a details object that is not an object, or counts
/// that contradict each other. What such a usage billed is unknown, and no number is booked for it.
///
/// Only the groups that are documented as disjoint are summed. The prompt cache group is what was read, what was
/// written and what missed the cache (DeepSeek's hit and miss, OpenRouter's read and write): together at most the
/// prompt. Accepted and rejected predictions together are at most the completion. Modalities (text, audio, image)
/// overlap each other and the cache, and are never summed with anything: each detail is at most the total of its
/// own side. Across the sides, prompt and completion are disjoint, so the larger of the prompt's largest detail and
/// its cache group, and the same for the completion, stay within `total_tokens`.
pub(crate) fn usage_malformed(u: &Value) -> bool {
    let Some(o) = u.as_object() else { return true };
    if counts_malformed(u) || money_malformed(o) {
        return true;
    }
    let mut details = Vec::new();
    for key in ["prompt_tokens_details", "completion_tokens_details"] {
        match o.get(key) {
            None | Some(Value::Null) => details.push(None),
            Some(Value::Object(d)) => details.push(Some(d)),
            Some(_) => return true,
        }
    }
    let num = |v: Option<&Value>| v.and_then(Value::as_u64);
    // The wholes are the ones the bill uses, so a count the server left out and a total lets one be derived first;
    // with neither whole known, the total bounds both sides.
    let (prompt, completion) = derived_parts(u);
    let total = num(o.get("total_tokens"));
    let (prompt_total, completion_total) = (prompt.or(total), completion.or(total));
    let (prompt_details, completion_details) = (details[0], details[1]);
    let detail = |d: Option<&Map<String, Value>>, key: &str| num(d.and_then(|d| d.get(key)));
    let largest =
        |d: Option<&Map<String, Value>>, names: &[&str]| names.iter().filter_map(|k| detail(d, k)).max();
    let larger = |a: Option<u64>, b: Option<u64>| [a, b].into_iter().flatten().max();
    let read = larger(detail(prompt_details, "cached_tokens"), num(o.get("prompt_cache_hit_tokens")));
    let write = larger(detail(prompt_details, "cache_write_tokens"), detail(prompt_details, "cache_write"));
    let miss = num(o.get("prompt_cache_miss_tokens"));
    let sum = |parts: &[Option<u64>]| parts.iter().flatten().fold(0u64, |a, n| a.saturating_add(*n));
    let prompt_figure = [largest(prompt_details, &PROMPT_DETAILS), read, write, miss]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0)
        .max(sum(&[read, write, miss]));
    let predictions = sum(&[
        detail(completion_details, "accepted_prediction_tokens"),
        detail(completion_details, "rejected_prediction_tokens"),
    ]);
    let completion_figure = largest(completion_details, &COMPLETION_DETAILS).unwrap_or(0).max(predictions);
    if prompt_total.is_some_and(|t| prompt_figure > t)
        || completion_total.is_some_and(|t| completion_figure > t)
        || total.is_some_and(|t| prompt_figure.saturating_add(completion_figure) > t)
    {
        return true;
    }
    let disagree = |a: Option<u64>, b: Option<u64>| matches!((a, b), (Some(x), Some(y)) if x != y);
    disagree(detail(prompt_details, "cached_tokens"), num(o.get("prompt_cache_hit_tokens")))
        || disagree(detail(prompt_details, "cache_write_tokens"), detail(prompt_details, "cache_write"))
}

/// The usage object of the last chunk, normalised.
pub(crate) struct Normalized {
    pub(crate) usage: Usage,
    pub(crate) known: UsageKnown,
    /// OpenRouter's `usage.cost` (USD).
    pub(crate) cost: Option<f64>,
    /// `total_tokens`, for when the parts are missing.
    pub(crate) total: Option<u64>,
    /// A call on the caller's own key whose upstream charge is only partly known: what it cost is unknown, and no
    /// table price stands in for it.
    pub(crate) charge_unknown: bool,
}

impl Normalized {
    fn billing(&self) -> Billing {
        if self.charge_unknown {
            return Billing::unknown();
        }
        Billing {
            usage: self.usage,
            known: self.known,
            reported_cost_usd: self.cost,
            total_tokens: self.total,
            cache_write_5m: 0,
        }
    }
}

/// The prompt and completion counts shared by validation and billing. Derive a missing part only
/// when the total covers the other one. Otherwise the budget counts the total itself.
fn derived_parts(u: &Value) -> (Option<u64>, Option<u64>) {
    let num = |v: Option<&Value>| v.and_then(Value::as_u64);
    match (num(u.get("prompt_tokens")), num(u.get("completion_tokens")), num(u.get("total_tokens"))) {
        (Some(p), Some(c), Some(t)) => {
            // Grok counts reasoning separately. Add it only when it explains the entire gap.
            let reasoning = num(u.pointer("/completion_tokens_details/reasoning_tokens")).unwrap_or(0);
            if reasoning > 0 && p.checked_add(c).and_then(|n| n.checked_add(reasoning)) == Some(t) {
                (Some(p), Some(t - p))
            } else {
                (Some(p), Some(c))
            }
        }
        (Some(p), None, Some(t)) if t >= p => (Some(p), Some(t - p)),
        (None, Some(c), Some(t)) if t >= c => (Some(t - c), Some(c)),
        (p, c, _) => (p, c),
    }
}

/// What a usage says was charged.
pub(crate) enum Charge {
    /// No `cost`: the price table decides.
    Unreported,
    Known(f64),
    /// A call on the caller's own key whose accounting is incomplete: the fee alone would undercount.
    Unknown,
}

/// What the server charged, as draht reads it (packages/ai/src/utils/openrouter-cost.ts): the `cost`, and for a call on
/// the caller's own upstream key (`is_byok`) that fee plus the upstream inference cost. The upstream cost is known
/// when `upstream_inference_cost` is a positive number, or when both its prompt and completions parts are given; a
/// total and the sum of the parts that disagree count as the larger (pieces of the accounting can come in chunks of
/// their own, and a total of 0 beside parts of 0.6 and 0.3 is a part that was not yet known). Accounting that cannot
/// be completed is no cost (the fee alone would undercount), not a guess. A server that says nothing of `is_byok`
/// charged its `cost`.
pub(crate) fn reported_charge(u: &Value) -> Charge {
    let money = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0);
    let fee = money(u.get("cost"));
    if u.get("is_byok").and_then(Value::as_bool) != Some(true) {
        return fee.map_or(Charge::Unreported, Charge::Known);
    }
    let Some(fee) = fee else { return Charge::Unknown };
    let Some(details) = u.get("cost_details").filter(|d| d.is_object()) else { return Charge::Unknown };
    let parts = || {
        Some(
            money(details.get("upstream_inference_prompt_cost"))?
                + money(details.get("upstream_inference_completions_cost"))?,
        )
    };
    match (money(details.get("upstream_inference_cost")), parts()) {
        (Some(total), Some(parts)) => Charge::Known(fee + total.max(parts)),
        (None, Some(parts)) => Charge::Known(fee + parts),
        (Some(total), None) if total > 0.0 => Charge::Known(fee + total),
        _ => Charge::Unknown,
    }
}

/// Splits the API's usage object into the four counts ader tracks, without counting a token
/// twice, and says which of them the server reported.
///
/// `prompt_tokens` includes the cached part (`prompt_tokens_details.cached_tokens`, or
/// DeepSeek's `prompt_cache_hit_tokens`) and, on OpenRouter, the part written to the cache
/// (`prompt_tokens_details.cache_write_tokens`). `input` is what is left, the uncached prompt,
/// like Anthropic's `input_tokens`. `completion_tokens` usually includes reasoning tokens (see `derived_parts`).
/// A server that sends `total_tokens` and only one of the two parts gets the other derived
/// from it. OpenAI reports no cache writes, so `cache_write` stays unknown there. A missing
/// field is unknown, never 0. Input and output are tracked separately.
pub(crate) fn normalize_usage(u: &Value) -> Normalized {
    let num = |v: Option<&Value>| v.and_then(Value::as_u64);
    let details = u.get("prompt_tokens_details");
    // OpenRouter's `deferred_tools_details.total_tokens` counts tokens of the call that the other counts leave out: a
    // floor for the total.
    let total = [num(u.get("total_tokens")), num(u.pointer("/deferred_tools_details/total_tokens"))]
        .into_iter()
        .flatten()
        .max();
    // The prompt is fixed before generation. If the native total exceeds both parts
    // together, the completion may be stale or omit thinking tokens. Keep the prompt
    // and its cache breakdown. A deferred-tools floor spans several turns.
    let (prompt, completion) = match (derived_parts(u), num(u.get("total_tokens"))) {
        ((Some(p), Some(c)), Some(t)) if p.saturating_add(c) < t => (Some(p), None),
        (parts, _) => parts,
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
    let (cost, charge_unknown) = match reported_charge(u) {
        Charge::Known(c) => (Some(c), false),
        Charge::Unreported => (None, false),
        Charge::Unknown => (None, true),
    };
    Normalized { usage, known, cost, total, charge_unknown }
}

/// The assistant history entry back to a Chat Completions message.
fn assistant_message(blocks: &[Value]) -> Value {
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut details = None;
    let mut reasoning_content = None;
    let mut reasoning = None;
    let mut extra_content = None;
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or_default()),
            Some("tool_use") => {
                let mut call = json!({
                    "id": b.get("id").and_then(Value::as_str).unwrap_or_default(),
                    "type": "function",
                    "function": {
                        "name": b.get("name").and_then(Value::as_str).unwrap_or_default(),
                        // serde_json sorts object keys, so the same input always gives the same bytes.
                        "arguments": b.get("input").cloned().unwrap_or_else(|| json!({})).to_string(),
                    },
                });
                if let Some(extra) = b.get("extra_content") {
                    call["extra_content"] = extra.clone();
                }
                calls.push(call);
            }
            Some("reasoning_details") => details = b.get("details").cloned(),
            Some("reasoning_content") => reasoning_content = b.get("text").cloned(),
            Some("reasoning") => reasoning = b.get("text").cloned(),
            Some("extra_content") => extra_content = b.get("value").cloned(),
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
    if let Some(text) = reasoning_content {
        message["reasoning_content"] = text;
    }
    // OpenRouter sends the same reasoning as `reasoning_details`, which are what it wants back: its summary is not
    // replayed beside them.
    if let (Some(text), false) = (reasoning, message.get("reasoning_details").is_some()) {
        message["reasoning"] = text;
    }
    if let Some(extra) = extra_content {
        message["extra_content"] = extra;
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
    let max = answer_limit(flavor, &req.model, req.max_tokens);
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
            cache_ttl: crate::CacheTtl::default(),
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
