//! What a role's chain of models needs from the providers: the clients of the chain, which failures let the next
//! model take over, and whether it can take over a conversation another model has begun (docs/router.md).

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::error::LlmError;
use crate::provider::select;
use crate::{Billing, Message, Provider};

/// Longest tool call id every provider takes back.
const MAX_CALL_ID_BYTES: usize = 40;

/// What [`Provider::send_reporting`] says of the requests it makes for one call. The result of the call is the
/// outcome of the last request that was started and not reported as failed; when there is none (the call was refused
/// before anything was sent, or cancelled while it waited to send again) no request is behind the result.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Attempt {
    /// A request went out and has ended. `answer_began`: content of an answer arrived for it, whether or not an event
    /// told of it. A request that a cancel stopped before it left is not reported.
    Sent { answer_began: bool },
    /// That request failed and is sent again after `wait`, as attempt `next` (from 2) of at most `of`. `billing` is
    /// `None` when the provider reported no bill for it.
    Failed { outcome: &'static str, billing: Option<Billing>, wait: Duration, next: u32, of: u32 },
}

impl LlmError {
    /// A stable name for the kind of failure, shorter than any credential.
    pub fn code(&self) -> &'static str {
        match self.kind() {
            Self::MissingCredentials | Self::NotConfigured(_) => "not_configured",
            Self::Setup(_) => "setup",
            Self::Auth(_) => "auth",
            Self::RateLimited { .. } => "rate_limited",
            Self::SpendLimitReached(_) => "spend_limit",
            Self::Overloaded { .. } => "overloaded",
            Self::InvalidRequest(_) => "invalid_request",
            Self::Api { status: 404, .. } => "not_found",
            Self::Api { status: 408, .. } => "timeout",
            Self::Api { status: 500.., .. } => "server_error",
            Self::Api { .. } => "api_error",
            Self::Network(_) => "unreachable",
            Self::Stream(_) => "stream_error",
            Self::ToolInput(_) => "cut_off",
            Self::Cancelled => "cancelled",
            // `kind` has removed these.
            Self::Billed { .. } | Self::Retried { .. } | Self::WithUsage { .. } => "error",
        }
    }

    /// Whether another model may answer instead: the provider is not there, is overloaded or failing, or does not
    /// have the model. Not for a refused key, a spend limit or a rejected request (the user has to see those), and
    /// not once an answer has begun ([`LlmError::Stream`]).
    pub fn lets_next_model_answer(&self) -> bool {
        matches!(
            self.code(),
            "not_configured"
                | "rate_limited"
                | "overloaded"
                | "not_found"
                | "timeout"
                | "server_error"
                | "unreachable"
        )
    }
}

/// One model of a [`Chain`].
pub struct ChainModel {
    /// `provider/model-id`.
    pub name: String,
    /// The error says why this environment cannot call the model.
    pub client: Result<Box<dyn Provider>, LlmError>,
}

/// The models of a role in the order they are tried, with a client for each that can be called.
pub struct Chain {
    role: String,
    models: Vec<ChainModel>,
    warnings: Vec<String>,
}

impl Chain {
    /// An error when there is no model that can be called.
    pub fn new(role: impl Into<String>, models: Vec<ChainModel>) -> Result<Self, LlmError> {
        let role = role.into();
        if !models.iter().any(|m| m.client.is_ok()) {
            let why: Vec<String> = models
                .iter()
                .filter_map(|m| m.client.as_ref().err().map(|e| format!("{}: {e}", m.name)))
                .collect();
            return Err(LlmError::NotConfigured(format!(
                "no model of role `{role}` can be called: {}",
                if why.is_empty() { "the chain is empty".to_owned() } else { why.join("; ") }
            )));
        }
        Ok(Self { role, models, warnings: Vec::new() })
    }

    /// The chain of `models` (`provider/model-id`), configured from the process environment. A provider the
    /// environment does not have is kept with its reason; one that is set up wrongly is an error.
    pub fn from_env(role: &str, models: &[String]) -> Result<Self, LlmError> {
        Self::from_lookup(role, models, &ader_credentials::var)
    }

    fn from_lookup(
        role: &str,
        models: &[String],
        get: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, LlmError> {
        let clients = models.iter().map(|name| match select(name, get) {
            Err(e) if !e.lets_next_model_answer() => Err(e),
            client => Ok(ChainModel { name: name.clone(), client }),
        });
        Self::new(role, clients.collect::<Result<_, _>>()?)
    }

    /// What the front end must be told about the chain, at the start of every task.
    #[must_use]
    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    /// At least one.
    pub fn models(&self) -> &[ChainModel] {
        &self.models
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// Why a conversation cannot be continued by another model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotReplayable {
    /// A block that only the model that wrote it can take back: signed or opaque reasoning.
    Bound(&'static str),
    /// The last turn is an unfinished answer (`pause_turn`).
    Paused,
    /// A turn whose content has no exact counterpart in the other provider's format.
    Shape(&'static str),
}

impl fmt::Display for NotReplayable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bound(block) => {
                write!(f, "the conversation holds a `{block}` block that only its own model can take back")
            }
            Self::Paused => f.write_str("the last turn is paused and only its own model can continue it"),
            Self::Shape(what) => {
                write!(f, "the conversation holds {what}, which cannot be passed on unchanged")
            }
        }
    }
}

/// Whether a model of provider `to` can continue `history`, which `from` was answering last, with nothing lost.
///
/// Between two Claude models the history goes back as it is: the API documents that a thinking block the new model
/// cannot read is no error and is left out for that request only. Any other change of model needs a history of plain
/// text and tool calls, which both request formats carry whole; thinking and other opaque blocks would have to be
/// dropped, so they are refused.
pub fn check_replay(from: &str, to: &str, history: &[Message]) -> Result<(), NotReplayable> {
    if matches!(history.last(), Some(Message::Assistant { .. })) {
        return Err(NotReplayable::Paused);
    }
    if from == "anthropic" && to == "anthropic" {
        return Ok(());
    }
    let mut ids = HashSet::new();
    for message in history {
        if let Message::Assistant { blocks } = message {
            check_plain(blocks, &mut ids)?;
        }
    }
    Ok(())
}

/// A turn both formats hold whole: one text at most, then the calls.
fn check_plain<'a>(blocks: &'a [Value], ids: &mut HashSet<&'a str>) -> Result<(), NotReplayable> {
    use NotReplayable::Shape;
    if blocks.is_empty() {
        return Err(Shape("an empty turn"));
    }
    for (i, block) in blocks.iter().enumerate() {
        let field = |name: &str| block.get(name).and_then(Value::as_str).unwrap_or_default();
        match field("type") {
            "text" => {
                only(block, &["type", "text"])?;
                if i > 0 {
                    return Err(Shape("text behind other content of its turn"));
                }
                // Anthropic refuses a blank text block.
                if field("text").trim().is_empty() {
                    return Err(Shape("a blank text"));
                }
            }
            "tool_use" => {
                only(block, &["type", "id", "name", "input", "caller"])?;
                let id = field("id");
                let portable = (1..=MAX_CALL_ID_BYTES).contains(&id.len())
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                if !portable {
                    return Err(Shape("a tool call id that other providers do not accept"));
                }
                if !ids.insert(id) {
                    return Err(Shape("a tool call id used twice"));
                }
            }
            kind => return Err(NotReplayable::Bound(known_block(kind))),
        }
    }
    Ok(())
}

/// Refuses a block with a field that the other format has no place for. A null says nothing, and neither does the
/// `caller` of a direct call, the only kind ader offers.
fn only(block: &Value, fields: &[&str]) -> Result<(), NotReplayable> {
    for (name, value) in block.as_object().into_iter().flatten() {
        if value.is_null() {
            continue;
        }
        if name == "extra_content" {
            return Err(NotReplayable::Bound("extra_content"));
        }
        let direct = name != "caller" || value.get("type").and_then(Value::as_str) == Some("direct");
        if !fields.contains(&name.as_str()) || !direct {
            return Err(NotReplayable::Shape("a block with fields of one provider"));
        }
    }
    Ok(())
}

/// The type is the server's text: only the names ader knows are repeated.
fn known_block(kind: &str) -> &'static str {
    [
        "thinking",
        "redacted_thinking",
        "reasoning",
        "reasoning_content",
        "reasoning_details",
        "extra_content",
        "compaction",
    ]
    .into_iter()
    .find(|known| *known == kind)
    .unwrap_or("provider-specific")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const KEY: &str = "key-1234-abcdefgh";

    fn lookup(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
    }

    fn names(models: &[&str]) -> Vec<String> {
        models.iter().map(|m| (*m).to_owned()).collect()
    }

    #[test]
    fn a_model_the_environment_does_not_have_stays_in_the_chain_with_its_reason() {
        let get = lookup(&[("OPENAI_API_KEY", KEY)]);
        let models = names(&["anthropic/a", "google/g", "openai-compat/c", "openai/o"]);
        let chain = Chain::from_lookup("r", &models, &get).unwrap();
        let codes: Vec<Option<&str>> =
            chain.models().iter().map(|m| m.client.as_ref().err().map(LlmError::code)).collect();
        assert_eq!(codes, [Some("not_configured"), Some("not_configured"), Some("not_configured"), None]);

        let e = Chain::from_lookup("r", &models[..2], &get).err().expect("no model is left").to_string();
        for part in ["role `r`", "anthropic/a", "ANTHROPIC_API_KEY", "google/g", "unknown provider"] {
            assert!(e.contains(part), "{part} missing in {e}");
        }
    }

    #[test]
    fn a_provider_that_is_set_up_wrongly_is_an_error_and_not_passed_over() {
        let get =
            lookup(&[("OPENAI_API_KEY", KEY), ("OPENROUTER_API_KEY", KEY), ("OPENROUTER_BASE_URL", "x")]);
        let e = Chain::from_lookup("r", &names(&["openai/o", "openrouter/a/b"]), &get).err().unwrap();
        assert!(matches!(&e, LlmError::Setup(m) if m.contains("OPENROUTER_BASE_URL")), "{e:?}");
    }

    #[test]
    fn only_a_provider_that_cannot_answer_lets_the_next_model_answer() {
        let api = |status| LlmError::Api { status, kind: "k".into(), message: "m".into() };
        let yes = [
            LlmError::Network("n".into()),
            LlmError::Overloaded { status: 529 },
            LlmError::RateLimited { retry_after: None, message: "m".into() },
            LlmError::MissingCredentials,
            LlmError::NotConfigured("n".into()),
            api(404),
            api(408),
            api(500),
            api(599),
        ];
        let no = [
            LlmError::Auth("a".into()),
            LlmError::SpendLimitReached("s".into()),
            LlmError::InvalidRequest("i".into()),
            LlmError::Stream("s".into()),
            LlmError::ToolInput("t".into()),
            LlmError::Setup("s".into()),
            LlmError::Cancelled,
            api(0),
            api(409),
            api(413),
        ];
        for (errors, expected) in [(&yes[..], true), (&no[..], false)] {
            for e in errors {
                let wrapped = LlmError::Billed { error: Box::new(e.clone()), billing: Billing::unknown() };
                assert_eq!((e.lets_next_model_answer(), wrapped.code()), (expected, e.code()), "{e:?}");
                assert!(e.code().len() < ader_credentials::MIN_CREDENTIAL_BYTES);
            }
        }
    }

    fn call(id: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": "codemode", "input": {"code": "1"}})
    }

    /// A conversation whose completed turns are `turns`, each answered.
    fn history(turns: &[Value]) -> Vec<Message> {
        let mut out = vec![Message::User { text: "go".into(), cache: false }];
        for turn in turns {
            out.push(Message::Assistant { blocks: turn.as_array().unwrap().clone() });
            out.push(Message::ToolResult {
                tool_use_id: "x".into(),
                content: "1".into(),
                is_error: false,
                cache: false,
            });
        }
        out
    }

    #[test]
    fn plain_text_and_calls_pass_between_all_providers() {
        let mut direct = call("toolu_01A-b");
        direct["caller"] = json!({"type": "direct"});
        let plain = history(&[
            json!([{"type": "text", "text": "I look.", "citations": null}, direct, call("t2")]),
            json!([call("t3")]),
        ]);
        for (from, to) in [("anthropic", "openai"), ("openai", "anthropic"), ("openrouter", "openrouter")] {
            assert_eq!(check_replay(from, to, &plain), Ok(()), "{from} to {to}");
            assert_eq!(check_replay(from, to, &history(&[])), Ok(()), "no turn yet");
        }
    }

    #[test]
    fn a_block_bound_to_its_model_passes_between_claude_models_only() {
        let thinking = json!({"type": "thinking", "thinking": "t", "signature": "s"});
        let mut signed = call("t1");
        signed["extra_content"] = json!({"google": {"thought_signature": "s"}});
        for (turn, block) in [
            (json!([thinking, call("t1")]), "thinking"),
            (json!([call("t1"), {"type": "reasoning_details", "details": []}]), "reasoning_details"),
            (json!([{"type": "reasoning_content", "text": "t"}, call("t1")]), "reasoning_content"),
            (json!([signed]), "extra_content"),
            (json!([{"type": "KEY-LIKE-SERVER-TEXT"}, call("t1")]), "provider-specific"),
        ] {
            // Bound also when a later turn is plain.
            let h = history(&[turn, json!([call("t2")])]);
            for (from, to) in
                [("anthropic", "openai"), ("openrouter", "anthropic"), ("openrouter", "openrouter")]
            {
                assert_eq!(check_replay(from, to, &h), Err(NotReplayable::Bound(block)), "{from} to {to}");
            }
            assert_eq!(check_replay("anthropic", "anthropic", &h), Ok(()));
        }
    }

    #[test]
    fn a_turn_the_other_format_would_change_is_refused() {
        let text = |t: &str| json!({"type": "text", "text": t});
        let mut programmatic = call("t1");
        programmatic["caller"] = json!({"type": "code_execution_20260120", "tool_id": "s"});
        for turn in [
            json!([]),
            json!([text(" \n"), call("t1")]),
            json!([text("a"), text("b"), call("t1")]),
            json!([call("t1"), text("after")]),
            json!([{"type": "text", "text": "a", "citations": [{"cited_text": "x"}]}]),
            json!([programmatic]),
            json!([call("functions.codemode:0")]),
            json!([call(&"x".repeat(41))]),
            json!([call("")]),
            json!([call("t1"), call("t1")]),
        ] {
            let h = history(std::slice::from_ref(&turn));
            assert!(matches!(check_replay("a", "b", &h), Err(NotReplayable::Shape(_))), "{turn}");
        }
        let repeated = history(&[json!([call("call_0")]), json!([call("call_0")])]);
        assert!(matches!(check_replay("a", "b", &repeated), Err(NotReplayable::Shape(_))));
    }

    #[test]
    fn a_paused_turn_is_continued_by_no_other_model() {
        let mut h = history(&[]);
        h.push(Message::Assistant { blocks: vec![json!({"type": "text", "text": "part"})] });
        for (from, to) in [("anthropic", "anthropic"), ("anthropic", "openai")] {
            assert_eq!(check_replay(from, to, &h), Err(NotReplayable::Paused));
        }
    }
}
