//! Anthropic Messages API client (blocking, streaming).

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::error::LlmError;
use crate::http::{
    checked_base, cut_off_text, error_secrets, error_text, known_reason, new_agent, redact_secrets, safe_url,
    secret_forms, with_retries, Call, Chunks, Failure, Sink,
};
#[cfg(test)]
use crate::http::{parse_retry_after, MAX_RETRY_AFTER_SECS};
use crate::sse::SseParser;
use crate::{
    Billing, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage, UsageKnown,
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
        let base = base_url.trim_end_matches('/');
        let (Auth::ApiKey(key) | Auth::BearerToken(key)) = &auth;
        Self {
            agent: new_agent(),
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
            Auth::ApiKey(k) | Auth::BearerToken(k) => error_secrets(&secret_forms(k)),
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
        };
        let secrets = self.secrets();
        let chunks = Chunks::open(call, cancel, &|status, raw, retry_after, complete| {
            http_error(status, raw, retry_after, complete, &secrets)
        })?;
        read_stream(&chunks, cancel, sink).map_err(Failure::from)
    }
}

impl Provider for Anthropic {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        if let Some(why) = &self.refused {
            return Err(LlmError::Setup(why.clone()));
        }
        validate(req)?;
        let body = serde_json::to_vec(&build_body(req, self.eager))
            .map_err(|e| LlmError::InvalidRequest(e.to_string()))?;
        let mut sink = Sink { f: on_event, count: 0 };
        let secrets = self.secrets();
        with_retries(self.backoff, cancel, &mut sink, req.token_allowance, |sink| {
            self.attempt(&body, cancel, sink)
        })
        .map_err(|e| e.redact(&|text| redact_secrets(text, &secrets)))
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
    secrets: &[String],
) -> LlmError {
    // The usage may be in the part that was not read: the call may have been billed, in an unknown
    // amount, and is not repeated.
    if !complete {
        return LlmError::from_api(status, "unknown", None, cut_off_text(status), retry_after)
            .with_billing(Billing::unknown());
    }
    let parsed: Option<Value> = serde_json::from_slice(raw).ok();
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
    // A failed attempt can have been billed; the budget needs to know before the retry decision.
    let (mut usage, mut seen) = (Usage::default(), UsageKnown::default());
    match parsed.as_ref().and_then(event_usage) {
        Some(u) => merge_usage(&mut usage, &mut seen, u),
        None => return error,
    }
    if seen == UsageKnown::default() {
        return error;
    }
    error.with_billing(billing_of(usage, seen))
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
    /// Which usage fields the server sent. A field it never sent is unknown, not 0.
    seen: UsageKnown,
    /// `message_start` seen: from here on errors carry the usage.
    started: bool,
}

impl Accumulator {
    /// What the call billed so far, with the fields the server never reported marked unknown.
    fn billing(&self) -> Billing {
        billing_of(self.usage, self.seen)
    }

    /// Attach what was billed to an error, once the message has started or usage was reported.
    fn fail(&self, e: LlmError) -> LlmError {
        if self.started || self.seen != UsageKnown::NONE {
            e.with_billing(self.billing())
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
                    merge_usage(&mut self.usage, &mut self.seen, u);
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
                    merge_usage(&mut self.usage, &mut self.seen, u);
                }
                if self.stop_reason.as_deref() == Some("max_tokens") && self.open_tool.is_some() {
                    return Err(LlmError::ToolInput(
                        "max_tokens reached while the tool input was still open".into(),
                    ));
                }
            }
            Some("message_stop") => return Ok(true),
            Some("error") => {
                // An error event can report what the attempt billed.
                if let Some(u) = event_usage(&ev) {
                    merge_usage(&mut self.usage, &mut self.seen, u);
                }
                return Err(self.stream_error(&ev, sink));
            }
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
            known: self.billing().known,
            reported_cost_usd: None,
            total_tokens: None,
            earlier_attempts: Vec::new(),
        })
    }
}

fn append(block: &mut Value, key: &str, extra: &str) {
    if let Some(Value::String(s)) = block.get_mut(key) {
        s.push_str(extra);
    }
}

/// Per field, the largest count any event reported (what was billed is never less than a count the
/// server reported, and a later event may carry a smaller interim one); fields absent from an event
/// keep their earlier value. `seen` records the counts that arrived.
fn merge_usage(usage: &mut Usage, seen: &mut UsageKnown, u: &Value) {
    let set = |key: &str, slot: &mut u64, seen: &mut bool| {
        if let Some(n) = u.get(key).and_then(Value::as_u64) {
            *slot = if *seen { (*slot).max(n) } else { n };
            *seen = true;
        }
    };
    set("input_tokens", &mut usage.input, &mut seen.input);
    set("output_tokens", &mut usage.output, &mut seen.output);
    set("cache_read_input_tokens", &mut usage.cache_read, &mut seen.cache_read);
    set("cache_creation_input_tokens", &mut usage.cache_write, &mut seen.cache_write);
}

/// The billing for counts and the fields that were reported. A cache count the server did not
/// send is unknown, not 0, whether or not input and output arrived: the flags stay per field.
fn billing_of(usage: Usage, seen: UsageKnown) -> Billing {
    Billing { usage, known: seen, reported_cost_usd: None, total_tokens: None }
}

/// The `usage` object of an error body or event, at the top level or inside `error`.
fn event_usage(v: &Value) -> Option<&Value> {
    // Each place is checked for an object before one is preferred: `"usage": null` beside a real
    // `error.usage` is no reason to lose the bill.
    // And an object with no count ader knows (`{}`, or only a field it does not read) has nothing to
    // bill: the first one with a usable count is the one.
    [v.get("usage"), v.pointer("/error/usage")]
        .into_iter()
        .flatten()
        .find(|u| COUNT_FIELDS.iter().any(|k| u.get(*k).and_then(Value::as_u64).is_some()))
}

/// The usage fields that [`merge_usage`] reads.
const COUNT_FIELDS: [&str; 4] =
    ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"];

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
