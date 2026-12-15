//! OpenAI-compatible Chat Completions client (blocking, streaming): OpenAI, OpenRouter and
//! local servers (llama.cpp, vLLM, Ollama's `/v1`).
//!
//! The agent loop keeps its history as Anthropic-shaped content blocks (`text`, `tool_use`).
//! This client builds the same blocks from the stream and converts them back to
//! `assistant.tool_calls` and `tool` messages on every request. The conversion is a pure
//! function of the history, so each request starts with the bytes of the previous one
//! (OpenAI-style caching matches prefixes automatically; there are no breakpoints to place and
//! nothing is padded to reach a cache threshold).

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::error::LlmError;
use crate::http::{new_agent, with_retries, Call, Chunks, Failure, Sink};
use crate::sse::SseParser;
use crate::{Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage, UsageKnown};

pub(crate) const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub(crate) const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// What the server behind the base URL is known to accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiFlavor {
    /// api.openai.com: `max_completion_tokens`, `reasoning_effort`.
    OpenAi,
    /// OpenRouter: `max_tokens`, `reasoning: {effort}`, reports `usage.cost`.
    OpenRouter,
    /// Any other server: only the common subset, no reasoning parameter.
    Compatible,
}

pub struct OpenAi {
    agent: ureq::Agent,
    url: String,
    /// Sent as `Authorization: Bearer`. Never printed.
    key: Option<String>,
    flavor: OpenAiFlavor,
    /// The price table applies only to the real OpenAI API; a local server may serve any model.
    priced: bool,
    backoff: Duration,
}

impl fmt::Debug for OpenAi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAi")
            .field("url", &self.url)
            .field("flavor", &self.flavor)
            .field("key", &self.key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl OpenAi {
    /// `base_url` is the API root, such as `https://api.openai.com/v1`; the endpoint is
    /// `<base_url>/chat/completions`.
    pub fn new(flavor: OpenAiFlavor, base_url: String, key: Option<String>) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            agent: new_agent(),
            url: format!("{base}/chat/completions"),
            key,
            flavor,
            priced: flavor == OpenAiFlavor::OpenAi && base == OPENAI_BASE_URL,
            backoff: Duration::from_millis(500),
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
        let chunks = Chunks::open(call, cancel, http_error)?;
        read_stream(&chunks, cancel, sink).map_err(Failure::from)
    }
}

impl Provider for OpenAi {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        let body = build_body(req, self.flavor);
        let mut sink = Sink { f: on_event, count: 0 };
        with_retries(self.backoff, cancel, &mut sink, |sink| self.attempt(&body, cancel, sink))
    }

    fn price(&self, model: &str, usage: &Usage) -> Option<f64> {
        if self.priced {
            openai_cost_usd(model, usage)
        } else {
            None
        }
    }
}

/// (input, cached input, output) in USD per million tokens.
fn openai_prices(model: &str) -> Option<(f64, f64, f64)> {
    // A dated snapshot (`gpt-4o-2024-08-06`) costs what its alias costs.
    let bytes = model.as_bytes();
    let base = match bytes.len().checked_sub(11) {
        Some(at)
            if bytes[at] == b'-'
                && model[at + 1..].split('-').all(|p| p.bytes().all(|b| b.is_ascii_digit())) =>
        {
            &model[..at]
        }
        _ => model,
    };
    match base {
        "gpt-4o" => Some((2.50, 1.25, 10.00)),
        "gpt-4o-mini" => Some((0.15, 0.075, 0.60)),
        "gpt-4.1" => Some((2.00, 0.50, 8.00)),
        "gpt-4.1-mini" => Some((0.40, 0.10, 1.60)),
        "gpt-4.1-nano" => Some((0.10, 0.025, 0.40)),
        _ => None,
    }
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

fn http_error(status: u16, raw: &[u8], retry_after: Option<Duration>) -> LlmError {
    let parsed: Option<Value> = serde_json::from_slice(raw).ok();
    let err = parsed.as_ref().and_then(|v| v.get("error"));
    let message = match err {
        Some(Value::String(s)) => s.clone(),
        Some(e) => e.get("message").and_then(Value::as_str).map(str::to_owned).unwrap_or_default(),
        None => String::new(),
    };
    let message = if !message.is_empty() {
        message
    } else if raw.is_empty() {
        format!("HTTP {status}")
    } else {
        String::from_utf8_lossy(raw).chars().take(500).collect()
    };
    let (kind, code) = error_kind_and_code(err);
    classify(status, &kind, code.as_deref(), message, retry_after)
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

fn read_stream(chunks: &Chunks, cancel: &AtomicBool, sink: &mut Sink<'_>) -> Result<Response, LlmError> {
    let mut parser = SseParser::default();
    let mut acc = Accumulator::default();
    loop {
        let chunk = match chunks.next(cancel) {
            Ok(Some(c)) => c,
            // Some servers close the connection without `[DONE]`; what matters is `finish_reason`.
            Ok(None) if acc.finish.is_some() => return acc.finish(),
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
                Ok(true) => return acc.finish(),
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

/// Builds the response from stream chunks.
#[derive(Default)]
struct Accumulator {
    id: String,
    model: String,
    text: String,
    calls: Vec<PartialCall>,
    finish: Option<String>,
    usage: Option<Value>,
}

impl Accumulator {
    /// The API bills what it streamed; usage arrives only in the last chunk, so an error
    /// before it carries none.
    fn fail(&self, e: LlmError) -> LlmError {
        match &self.usage {
            Some(u) => e.with_usage(normalize_usage(u).0),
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
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            return Err(self.stream_error(err, sink));
        }
        if let Some(id) = chunk.get("id").and_then(Value::as_str).filter(|_| self.id.is_empty()) {
            self.id = id.to_owned();
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str).filter(|_| self.model.is_empty()) {
            self.model = model.to_owned();
        }
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(u.clone());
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
            self.finish = Some(reason.to_owned());
        }
        Ok(false)
    }

    /// One `tool_calls` entry of a delta. The first fragment of a call has its `id` and
    /// `function.name`; later ones only carry `function.arguments`, addressed by `index`.
    fn fragment(&mut self, f: &Value, sink: &mut Sink<'_>) -> Result<(), LlmError> {
        let index = f.get("index").and_then(Value::as_u64);
        let id = f.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let slot = match index {
            Some(i) => self.calls.iter().position(|c| c.index == Some(i)),
            // Servers without `index`: a new `id` starts a call, anything else continues the last.
            None => {
                self.calls.len().checked_sub(1).filter(|&last| id.is_none_or(|id| self.calls[last].id == id))
            }
        };
        let slot = match slot {
            Some(s) => s,
            None => {
                self.calls.push(PartialCall { index, ..PartialCall::default() });
                self.calls.len() - 1
            }
        };
        let call = &mut self.calls[slot];
        if let Some(id) = id.filter(|_| call.id.is_empty()) {
            call.id = id.to_owned();
        }
        let function = f.get("function");
        // Some servers repeat the name in every fragment; the first one counts.
        if let Some(name) =
            function.and_then(|x| x.get("name")).and_then(Value::as_str).filter(|n| !n.is_empty())
        {
            if call.name.is_empty() {
                call.name = name.to_owned();
            }
        }
        if !call.announced && !call.name.is_empty() {
            call.announced = true;
            sink.emit(StreamEvent::ToolUseStart { name: &call.name });
        }
        // `arguments` is a string of JSON fragments; a few servers send the finished object.
        let args = match function.and_then(|x| x.get("arguments")) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
        };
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
        if sink.count == 0 {
            classify(0, &kind, code.as_deref(), message, None)
        } else {
            LlmError::Stream(format!("{kind}: {message}"))
        }
    }

    fn finish(mut self) -> Result<Response, LlmError> {
        self.build().map_err(|e| self.fail(e))
    }

    fn build(&mut self) -> Result<Response, LlmError> {
        let Some(finish) = self.finish.clone() else {
            return Err(LlmError::Stream("stream ended without finish_reason".into()));
        };
        let stop_reason = match finish.as_str() {
            "stop" => StopReason::EndTurn,
            "tool_calls" | "function_call" => StopReason::ToolUse,
            "length" => StopReason::MaxTokens,
            "content_filter" => StopReason::Refusal,
            other => StopReason::Other(other.to_owned()),
        };
        let refused = stop_reason == StopReason::Refusal;
        let mut blocks = Vec::new();
        if !self.text.is_empty() {
            blocks.push(json!({"type": "text", "text": self.text}));
        }
        let mut tool_uses = Vec::new();
        // A refusal can cut a call off mid-input and the partial output is to be discarded.
        for (i, call) in self.calls.iter().enumerate().filter(|_| !refused) {
            let id = if call.id.is_empty() {
                // A server without ids: stable and unique within the conversation.
                format!("call_{}_{i}", if self.id.is_empty() { "x" } else { &self.id })
            } else {
                call.id.clone()
            };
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
        let (usage, known, reported_cost_usd) = match &self.usage {
            Some(u) => normalize_usage(u),
            None => (Usage::default(), UsageKnown::NONE, None),
        };
        Ok(Response {
            id: std::mem::take(&mut self.id),
            model: std::mem::take(&mut self.model),
            blocks,
            text: std::mem::take(&mut self.text),
            tool_uses,
            stop_reason,
            usage,
            known,
            reported_cost_usd,
        })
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

/// Splits the API's usage object into the four counts ader tracks, without counting a token
/// twice, and says which of them the server reported.
///
/// `prompt_tokens` includes the cached part (`prompt_tokens_details.cached_tokens`, or
/// DeepSeek's `prompt_cache_hit_tokens`) and, on OpenRouter, the part written to the cache
/// (`prompt_tokens_details.cache_write_tokens`). `input` is what is left, the uncached prompt,
/// like Anthropic's `input_tokens`. `completion_tokens` already includes reasoning tokens.
/// OpenAI reports no cache writes, so `cache_write` stays unknown there. A missing field is
/// unknown, never 0. The last value is OpenRouter's `usage.cost` (USD).
pub(crate) fn normalize_usage(u: &Value) -> (Usage, UsageKnown, Option<f64>) {
    let num = |v: Option<&Value>| v.and_then(Value::as_u64);
    let details = u.get("prompt_tokens_details");
    let prompt = num(u.get("prompt_tokens"));
    let completion = num(u.get("completion_tokens"));
    let read =
        num(details.and_then(|d| d.get("cached_tokens"))).or_else(|| num(u.get("prompt_cache_hit_tokens")));
    let write = num(details.and_then(|d| d.get("cache_write_tokens")))
        .or_else(|| num(details.and_then(|d| d.get("cache_write"))));
    let known = UsageKnown {
        tokens: prompt.is_some() && completion.is_some(),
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
    (usage, known, cost)
}

/// The assistant history entry back to a Chat Completions message.
fn assistant_message(blocks: &[Value]) -> Value {
    let mut text = String::new();
    let mut calls = Vec::new();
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
            // Thinking and unknown block types have no Chat Completions counterpart.
            _ => {}
        }
    }
    let content = if text.is_empty() && !calls.is_empty() { Value::Null } else { Value::String(text) };
    let mut message = json!({"role": "assistant", "content": content});
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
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
    let mut body: Vec<(&'static str, Value)> = vec![
        ("model", json!(req.model)),
        ("stream", json!(true)),
        ("stream_options", json!({"include_usage": true})),
        (
            if flavor == OpenAiFlavor::OpenAi { "max_completion_tokens" } else { "max_tokens" },
            json!(req.max_tokens),
        ),
    ];
    if let Some(effort) = &req.effort {
        match flavor {
            // OpenAI knows low, medium and high everywhere; the levels above map to high.
            OpenAiFlavor::OpenAi => {
                let level = if matches!(effort.as_str(), "xhigh" | "max") { "high" } else { effort };
                body.push(("reasoning_effort", json!(level)));
            }
            OpenAiFlavor::OpenRouter => {
                body.push(("reasoning", json!({"effort": if effort == "max" { "xhigh" } else { effort }})));
            }
            OpenAiFlavor::Compatible => {}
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

    #[test]
    fn dated_snapshots_use_the_alias_price() {
        assert_eq!(openai_prices("gpt-4o-2024-08-06"), openai_prices("gpt-4o"));
        assert_eq!(openai_prices("gpt-4.1-mini-2025-04-14"), openai_prices("gpt-4.1-mini"));
        assert_eq!(openai_prices("gpt-4o-mini"), Some((0.15, 0.075, 0.60)));
        assert_eq!(openai_prices("gpt-4o-x"), None);
        assert_eq!(openai_prices("o3"), None);
    }

    fn norm(u: Value) -> (Usage, UsageKnown, Option<f64>) {
        normalize_usage(&u)
    }

    #[test]
    fn openai_usage_does_not_count_cached_tokens_twice() {
        // prompt_tokens includes the 1920 cached ones; completion_tokens includes the reasoning ones.
        let (usage, known, cost) = norm(json!({
            "prompt_tokens": 2006, "completion_tokens": 300, "total_tokens": 2306,
            "prompt_tokens_details": {"cached_tokens": 1920, "audio_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 128}
        }));
        assert_eq!(usage, Usage { input: 86, output: 300, cache_read: 1920, cache_write: 0 });
        // OpenAI reports no cache writes: unknown, not 0.
        assert_eq!(known, UsageKnown { tokens: true, cache_read: true, cache_write: false });
        assert_eq!(cost, None);
        assert_eq!(usage.input + usage.cache_read, 2006);
    }

    #[test]
    fn openrouter_usage_with_cache_write_and_cost() {
        let (usage, known, cost) = norm(json!({
            "prompt_tokens": 1500, "completion_tokens": 40, "total_tokens": 1540, "cost": 0.000215,
            "prompt_tokens_details": {"cached_tokens": 1000, "cache_write_tokens": 400}
        }));
        assert_eq!(usage, Usage { input: 100, output: 40, cache_read: 1000, cache_write: 400 });
        assert_eq!(known, UsageKnown::ALL);
        assert_eq!(cost, Some(0.000215));
    }

    #[test]
    fn missing_fields_are_unknown_not_zero() {
        let (usage, known, cost) = norm(json!({"prompt_tokens": 10, "completion_tokens": 2}));
        assert_eq!(usage, Usage { input: 10, output: 2, cache_read: 0, cache_write: 0 });
        assert_eq!(known, UsageKnown { tokens: true, cache_read: false, cache_write: false });
        assert_eq!(cost, None);
        let (_, known, _) = norm(json!({"prompt_tokens": 10}));
        assert!(!known.tokens);
        let (_, known, _) = norm(json!({}));
        assert_eq!(known, UsageKnown::NONE);
        // An explicit 0 is a reported 0.
        let (_, known, _) = norm(json!({"prompt_tokens": 1, "completion_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": 0}}));
        assert!(known.cache_read);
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

    #[test]
    fn effort_maps_per_flavor() {
        let req = |effort: &str| Request {
            model: "m".into(),
            system: vec![],
            tool: crate::Tool { name: "codemode".into(), description: "d".into(), input_schema: json!({}) },
            messages: vec![],
            max_tokens: 7,
            effort: Some(effort.into()),
        };
        let body = |flavor, effort: &str| -> Value {
            serde_json::from_slice(&build_body(&req(effort), flavor)).unwrap()
        };
        assert_eq!(body(OpenAiFlavor::OpenAi, "low")["reasoning_effort"], "low");
        assert_eq!(body(OpenAiFlavor::OpenAi, "max")["reasoning_effort"], "high");
        assert_eq!(body(OpenAiFlavor::OpenAi, "low")["max_completion_tokens"], 7);
        assert_eq!(body(OpenAiFlavor::OpenRouter, "xhigh")["reasoning"]["effort"], "xhigh");
        assert_eq!(body(OpenAiFlavor::OpenRouter, "max")["reasoning"]["effort"], "xhigh");
        assert_eq!(body(OpenAiFlavor::OpenRouter, "medium")["max_tokens"], 7);
        let plain = body(OpenAiFlavor::Compatible, "high");
        assert!(plain.get("reasoning").is_none() && plain.get("reasoning_effort").is_none());
    }
}
