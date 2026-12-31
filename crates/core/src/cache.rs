//! Whether the provider still had what the last request of a conversation left in its cache, and if not, why.
//!
//! Every request repeats the one before it and adds to its end, so a provider that caches can read back all of
//! that. If it read less, somebody pays for the same tokens again, and nothing else says so: the answer is the same.

use std::time::{Duration, Instant};

use ader_llm::{CacheTtl, Message, Response};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MODEL_CHANGED: &str = "model_changed";
pub(crate) const PREFIX_CHANGED: &str = "prefix_changed";
const HISTORY_CHANGED: &str = "history_changed";
pub(crate) const EXPIRED: &str = "expired";
pub(crate) const UNEXPLAINED: &str = "unexplained";

/// A request read less from the cache than the request before it had left there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheMiss {
    /// - `model_changed`: another model answered before. Caches belong to one model.
    /// - `prefix_changed`: the tool definition or the system prompt is not the same.
    /// - `history_changed`: an earlier message is not the same.
    /// - `expired`: the last request is longer ago than the cache lives.
    /// - `unexplained`: ader sent the same bytes in time, and the provider did not have them.
    pub reason: &'static str,
    /// Tokens the request before left in the cache.
    pub expected: u64,
    /// Tokens this request read from it.
    pub read: u64,
}

impl CacheMiss {
    /// ader promises to change neither the prefix nor a message that was sent, so this is a defect of ader or
    /// of the tools a server offers, not of the user's timing or the provider's.
    pub fn is_regression(&self) -> bool {
        matches!(self.reason, PREFIX_CHANGED | HISTORY_CHANGED)
    }

    pub fn fields(&self) -> Value {
        json!({"reason": self.reason, "expected": self.expected, "read": self.read})
    }
}

type Fingerprint = [u8; 32];

/// What the last answered request of a conversation left in the provider's cache.
#[derive(Debug, Clone)]
pub(crate) struct Left {
    model: String,
    prefix_hash: String,
    /// How many messages it had, and their fingerprint.
    pub(crate) messages: usize,
    fingerprint: Fingerprint,
    tokens: u64,
    sent: Instant,
    /// How long it stays there after `sent`, whatever the next request asks for.
    ttl: CacheTtl,
}

/// A request that is about to be sent.
pub(crate) struct Sending {
    messages: usize,
    fingerprint: Fingerprint,
    /// The same messages as in the request before, as far as that one went.
    same_history: bool,
    /// When the attempt that is answered began.
    at: Instant,
}

impl Sending {
    pub(crate) fn new(messages: &[Message], left: Option<&Left>) -> Self {
        let mut hasher = Sha256::new();
        let mut same_history = false;
        for (i, message) in messages.iter().enumerate() {
            add(&mut hasher, message);
            if let Some(left) = left.filter(|left| left.messages == i + 1) {
                same_history = left.fingerprint == Fingerprint::from(hasher.clone().finalize());
            }
        }
        let fingerprint = hasher.finalize().into();
        Self { messages: messages.len(), fingerprint, same_history, at: Instant::now() }
    }

    /// The attempt failed, and the next one begins after `wait`.
    pub(crate) fn again_after(&mut self, wait: Duration) {
        self.at = Instant::now() + wait;
    }

    /// Compares the answer of `model` (`provider/model-id`) with what `left` promised, and leaves there what
    /// this request put into the cache.
    pub(crate) fn answered(
        self,
        left: &mut Option<Left>,
        model: &str,
        prefix_hash: &str,
        ttl: CacheTtl,
        response: &Response,
    ) -> Option<CacheMiss> {
        let (usage, known) = (&response.usage, response.known);
        // Anthropic caches exactly up to the breakpoints. The others cache when they want to and in steps, and most
        // report no writes, so all that can be asked of them is not to read less than the time before.
        let explicit = model.starts_with("anthropic/");
        let tokens =
            if explicit { usage.cache_read.saturating_add(usage.cache_write) } else { usage.cache_read };
        let now = Left {
            model: model.to_owned(),
            prefix_hash: prefix_hash.to_owned(),
            messages: self.messages,
            fingerprint: self.fingerprint,
            tokens,
            sent: self.at,
            ttl,
        };
        let before = left.replace(now)?;
        if !known.cache_read || usage.cache_read >= before.tokens {
            return None;
        }
        let reason = self.reason(&before, model, prefix_hash);
        Some(CacheMiss { reason, expected: before.tokens, read: usage.cache_read })
    }

    fn reason(&self, before: &Left, model: &str, hash: &str) -> &'static str {
        if before.model != model {
            MODEL_CHANGED
        } else if before.prefix_hash != hash {
            PREFIX_CHANGED
        } else if !self.same_history {
            HISTORY_CHANGED
        } else if self.at.saturating_duration_since(before.sent) >= before.ttl.duration() {
            EXPIRED
        } else {
            UNEXPLAINED
        }
    }
}

/// Adds what the provider sees of `message`: not the breakpoint, which moves with every request.
fn add(hasher: &mut Sha256, message: &Message) {
    let seen = match message {
        Message::User { text, .. } => json!(["user", text]),
        Message::Assistant { blocks } => json!(["assistant", blocks]),
        Message::ToolResult { tool_use_id, content, is_error, .. } => {
            json!(["result", tool_use_id, content, is_error])
        }
    }
    .to_string();
    hasher.update((seen.len() as u64).to_le_bytes());
    hasher.update(seen);
}

#[cfg(test)]
mod tests {
    use ader_llm::{StopReason, Usage, UsageKnown};

    use super::*;

    const MODEL: &str = "anthropic/m";

    fn user(text: &str, cache: bool) -> Message {
        Message::User { text: text.into(), cache }
    }

    fn answer(cache_read: u64, cache_write: u64) -> Response {
        Response {
            id: String::new(),
            model: String::new(),
            blocks: Vec::new(),
            text: String::new(),
            tool_uses: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: Usage { input: 1, output: 1, cache_read, cache_write },
            known: UsageKnown::ALL,
            reported_cost_usd: None,
            total_tokens: None,
            cache_write_5m: 0,
            earlier_attempts: Vec::new(),
        }
    }

    /// What is left after a request with the messages "a" and "b", of which 1000 tokens were cached.
    fn left(model: &str) -> Option<Left> {
        let mut left = None;
        let sending = Sending::new(&[user("a", true), user("b", true)], None);
        let first = sending.answered(&mut left, model, "h", CacheTtl::FiveMinutes, &answer(400, 600));
        assert_eq!(first, None, "nothing was promised yet");
        left
    }

    fn next(
        left: &mut Option<Left>,
        model: &str,
        hash: &str,
        messages: &[Message],
        read: u64,
    ) -> Option<CacheMiss> {
        let sending = Sending::new(messages, left.as_ref());
        sending.answered(left, model, hash, CacheTtl::FiveMinutes, &answer(read, 10))
    }

    #[test]
    fn a_request_that_reads_all_that_was_left_is_no_miss() {
        // The breakpoints have moved, which is no change.
        let messages = [user("a", false), user("b", true), user("c", true)];
        assert_eq!(next(&mut left(MODEL), MODEL, "h", &messages, 1000), None);
        // Not even with another prefix: what counts is what the provider read.
        assert_eq!(next(&mut left(MODEL), MODEL, "other", &messages, 1000), None);
    }

    #[test]
    fn a_miss_names_what_changed() {
        let same = [user("a", false), user("b", true), user("c", true)];
        let edited = [user("a", false), user("B", true), user("c", true)];
        let reason = |model, hash, messages: &[Message]| {
            let miss = next(&mut left(MODEL), model, hash, messages, 400).unwrap();
            assert_eq!((miss.expected, miss.read), (1000, 400));
            (miss.reason, miss.is_regression())
        };
        assert_eq!(reason("anthropic/n", "h", &same), (MODEL_CHANGED, false));
        assert_eq!(reason(MODEL, "other", &same), (PREFIX_CHANGED, true));
        assert_eq!(reason(MODEL, "h", &edited), (HISTORY_CHANGED, true));
        assert_eq!(reason(MODEL, "h", &same[..1]), (HISTORY_CHANGED, true));
        assert_eq!(reason(MODEL, "h", &same), (UNEXPLAINED, false));
    }

    #[test]
    fn a_pause_expires_a_cache_by_its_own_lifetime() {
        // The lifetime is that of the request before; the one that comes now always asks for the other.
        let reason = |minutes: u64, ttl| {
            let mut left = left(MODEL);
            left.as_mut().unwrap().ttl = ttl;
            let mut sending = Sending::new(&[user("a", false), user("b", true)], left.as_ref());
            sending.at = left.as_ref().unwrap().sent + Duration::from_secs(minutes * 60);
            let other = if ttl == CacheTtl::OneHour { CacheTtl::FiveMinutes } else { CacheTtl::OneHour };
            let miss = sending.answered(&mut left, MODEL, "h", other, &answer(0, 10)).unwrap();
            assert_eq!(left.unwrap().ttl, other);
            miss.reason
        };
        assert_eq!(reason(4, CacheTtl::FiveMinutes), UNEXPLAINED);
        assert_eq!(reason(5, CacheTtl::FiveMinutes), EXPIRED);
        assert_eq!(reason(59, CacheTtl::OneHour), UNEXPLAINED);
        assert_eq!(reason(60, CacheTtl::OneHour), EXPIRED);
    }

    #[test]
    fn the_wait_before_a_retry_counts_as_a_pause() {
        let mut left = left(MODEL);
        let mut sending = Sending::new(&[user("a", false), user("b", true)], left.as_ref());
        sending.again_after(CacheTtl::FiveMinutes.duration());
        let miss = sending.answered(&mut left, MODEL, "h", CacheTtl::FiveMinutes, &answer(0, 10));
        assert_eq!(miss.unwrap().reason, EXPIRED);
    }

    #[test]
    fn a_provider_that_caches_by_itself_only_has_to_keep_what_it_read_before() {
        let messages = [user("a", false), user("b", true), user("c", true)];
        let model = "openai/m";
        assert_eq!(next(&mut left(model), model, "h", &messages, 400), None);
        assert_eq!(next(&mut left(model), model, "h", &messages, 0).map(|m| m.expected), Some(400));
    }

    #[test]
    fn an_unreported_read_is_not_a_miss() {
        let mut left = left(MODEL);
        let mut response = answer(0, 0);
        response.known.cache_read = false;
        let sending = Sending::new(&[user("a", true)], left.as_ref());
        assert_eq!(sending.answered(&mut left, MODEL, "h", CacheTtl::FiveMinutes, &response), None);
    }
}
