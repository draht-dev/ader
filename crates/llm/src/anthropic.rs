//! Anthropic Messages API client (blocking, streaming).

use std::fmt;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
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
const ERROR_BODY_LIMIT: u64 = 64 * 1024;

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

    fn post(&self, body: &[u8]) -> Result<ureq::http::Response<ureq::Body>, LlmError> {
        let req = self
            .agent
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .header("anthropic-version", API_VERSION);
        let req = match &self.auth {
            Auth::ApiKey(k) => req.header("x-api-key", k),
            Auth::BearerToken(t) => req.header("authorization", format!("Bearer {t}")),
        };
        req.send(body).map_err(|e| LlmError::Network(e.to_string()))
    }

    fn attempt(&self, body: &[u8], cancel: &AtomicBool, sink: &mut Sink<'_>) -> Result<Response, LlmError> {
        let resp = self.post(body)?;
        let status = resp.status().as_u16();
        if status >= 300 {
            let retry_after =
                resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(parse_retry_after);
            let mut raw = Vec::new();
            // A failed read leaves an empty body; the status alone still classifies the error.
            let _ = resp.into_body().into_reader().take(ERROR_BODY_LIMIT).read_to_end(&mut raw);
            return Err(http_error(status, &raw, retry_after));
        }
        read_stream(resp.into_body().into_reader(), cancel, sink)
    }
}

impl Provider for Anthropic {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        let body = serde_json::to_vec(&build_body(req, self.eager))
            .map_err(|e| LlmError::InvalidRequest(e.to_string()))?;
        let mut sink = Sink { f: on_event, count: 0 };
        let mut attempt = 0;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(LlmError::Cancelled);
            }
            match self.attempt(&body, cancel, &mut sink) {
                // Once the caller has seen output, a retry would duplicate it.
                Err(e) if sink.count == 0 && e.is_retryable() && attempt < MAX_RETRIES => {
                    let wait = match &e {
                        LlmError::RateLimited { retry_after: Some(d) } => (*d).min(MAX_RETRY_WAIT),
                        _ => self.backoff * 2u32.pow(attempt),
                    };
                    attempt += 1;
                    sleep(wait, cancel)?;
                }
                other => return other,
            }
        }
    }
}

fn sleep(total: Duration, cancel: &AtomicBool) -> Result<(), LlmError> {
    const SLICE: Duration = Duration::from_millis(50);
    let mut left = total;
    while !left.is_zero() {
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }
        let step = left.min(SLICE);
        thread::sleep(step);
        left -= step;
    }
    Ok(())
}

fn parse_retry_after(v: &str) -> Option<Duration> {
    // Only the delta-seconds form; an HTTP-date falls back to our own backoff.
    let secs: f64 = v.trim().parse().ok()?;
    (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs))
}

fn http_error(status: u16, raw: &[u8], retry_after: Option<Duration>) -> LlmError {
    let parsed: Option<Value> = serde_json::from_slice(raw).ok();
    let err = parsed.as_ref().and_then(|v| v.get("error"));
    let field = |name: &str| err.and_then(|e| e.get(name)).and_then(Value::as_str);
    let kind = field("type").unwrap_or("unknown");
    let message = match field("message") {
        Some(m) => m.to_owned(),
        None if raw.is_empty() => format!("HTTP {status}"),
        None => String::from_utf8_lossy(raw).chars().take(500).collect(),
    };
    LlmError::from_api(status, kind, message, retry_after)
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

fn read_stream(
    mut reader: impl Read,
    cancel: &AtomicBool,
    sink: &mut Sink<'_>,
) -> Result<Response, LlmError> {
    let mut parser = SseParser::default();
    let mut acc = Accumulator::default();
    let mut buf = [0u8; 8192];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => return Err(LlmError::Stream("connection closed before message_stop".into())),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(LlmError::Stream(format!("read failed: {e}"))),
        };
        parser.push(&buf[..n]);
        while let Some(data) = parser.next_event() {
            if cancel.load(Ordering::Relaxed) {
                return Err(LlmError::Cancelled);
            }
            if acc.handle(&data, sink)? {
                return acc.finish();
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
    /// Open tool_use block: (block index, partial JSON so far). Blocks never interleave.
    open_tool: Option<(usize, String)>,
    stop_reason: Option<String>,
    usage: Usage,
}

impl Accumulator {
    /// Returns `true` at `message_stop`.
    fn handle(&mut self, data: &str, sink: &mut Sink<'_>) -> Result<bool, LlmError> {
        let ev: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Stream(format!("invalid event JSON: {e}")))?;
        let index = ev.get("index").and_then(Value::as_u64).map(|i| i as usize);
        match ev.get("type").and_then(Value::as_str) {
            Some("message_start") => {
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
                if let (Some(p), Some((open, partial))) = (str_field("partial_json"), self.open_tool.as_mut())
                {
                    if Some(*open) == index {
                        partial.push_str(p);
                        sink.emit(StreamEvent::ToolInputDelta(p));
                    }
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
        let Some((open, _)) = &self.open_tool else {
            return Ok(());
        };
        if Some(*open) != index {
            return Ok(());
        }
        let Some((open, partial)) = self.open_tool.take() else {
            return Ok(());
        };
        let input: Value = if partial.trim().is_empty() {
            Value::Object(Map::new())
        } else {
            serde_json::from_str(&partial)
                .map_err(|e| LlmError::ToolInput(format!("tool input is not valid JSON: {e}")))?
        };
        if !input.is_object() {
            return Err(LlmError::ToolInput("tool input is not a JSON object".into()));
        }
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
            LlmError::from_api(0, kind, message, None)
        } else {
            LlmError::Stream(format!("{kind}: {message}"))
        }
    }

    fn finish(mut self) -> Result<Response, LlmError> {
        let refused = self.stop_reason.as_deref() == Some("refusal");
        match self.open_tool.take() {
            // A refusal can cut a tool call off mid-input; drop the unfinished block.
            Some((open, _)) if refused => self.blocks.truncate(open),
            Some(_) => return Err(LlmError::Stream("message ended inside a tool input".into())),
            None => {}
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
        for b in &self.blocks {
            let s = |k: &str| b.get(k).and_then(Value::as_str).map(str::to_owned);
            match b.get("type").and_then(Value::as_str) {
                Some("text") => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or("")),
                Some("tool_use") => tool_uses.push(ToolUse {
                    id: s("id").unwrap_or_default(),
                    name: s("name").unwrap_or_default(),
                    input: b.get("input").cloned().unwrap_or(Value::Null),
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
        if stop_reason == StopReason::Refusal {
            tool_uses.clear();
        }
        Ok(Response {
            id: self.id,
            model: self.model,
            blocks: self.blocks,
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
