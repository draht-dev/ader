//! The provider credentials of this process: which variables hold them, the shortest value ader
//! accepts, and where they come from. One place, so that the provider (which refuses a short key)
//! and the redactor (which masks the key) cannot disagree.
//!
//! A launcher can hand the credentials over on an inherited descriptor instead of the environment
//! ([`FD_VAR`] names it). They are then held here, in memory, and never enter ader's environment,
//! where any process of the same user could read them from `/proc/<pid>/environ`.

use std::ffi::OsString;
use std::io::Read;
use std::sync::OnceLock;

/// The shortest provider credential ader accepts and masks. A shorter value would mask ordinary
/// text, and could equal a word ader itself writes (a field name, a record type), which masking
/// would then rewrite. Every such word is shorter than this.
pub const MIN_CREDENTIAL_BYTES: usize = 16;

/// The variables the providers read their credential from (`ader-llm`'s `provider`).
pub const CREDENTIAL_VARS: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "OPENAI_COMPAT_API_KEY",
];

/// The base URLs and proxy settings a launcher may hand over besides the keys. A handover entry
/// outside [`CREDENTIAL_VARS`] and this list is refused. The evals kit keeps the same list in
/// `evals/spike0/lib/handover.sh`; a test compares them.
pub const HANDOVER_OTHER: [&str; 12] = [
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
    "OPENROUTER_BASE_URL",
    "OPENAI_COMPAT_BASE_URL",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

/// Words of the protocols ader speaks and of its own schemas that are at least
/// [`MIN_CREDENTIAL_BYTES`] long: record, block and event types, error codes, field names of the
/// provider APIs and of ader's records. Masking one of them would rewrite structure (a
/// `reasoning_details` key lost from a replayed block breaks OpenRouter's reasoning replay), so a
/// provider credential equal to one is refused at startup and a heuristic secret equal to one is
/// not masked. A test reads the sources and fails for a word of this shape that is missing here.
pub const PROTOCOL_WORDS: &[&str] = &[
    "ProviderDisabled",
    "accepted_prediction_tokens",
    "additionalProperties",
    "ambiguous_import",
    "ambiguous_symbol",
    "anthropic-claude-v1",
    "authentication_error",
    "azure-openai-responses-v1",
    "budget.declaration_tokens",
    "budget.max_file_kb",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "cache_write_tokens",
    "chat.completion.chunk",
    "compaction_delta",
    "completion_tokens",
    "completion_tokens_details",
    "config_chain_too_large",
    "content_block_delta",
    "content_block_start",
    "content_block_stop",
    "cost_unknown_calls",
    "coverage_incomplete",
    "declaration_tokens",
    "declarations.d.ts",
    "discarded_changes",
    "eager_input_streaming",
    "encrypted_content",
    "enforced_spend_limit_reached",
    "ephemeral_1h_input_tokens",
    "ephemeral_5m_input_tokens",
    "events_truncated",
    "exclusiveMaximum",
    "exclusiveMinimum",
    "google-gemini-v1",
    "hooks.truncate_kb",
    "host_calls_dropped",
    "importer_unparsed",
    "input_json_delta",
    "insufficient_quota",
    "invalid_request_error",
    "max_completion_tokens",
    "max_output_tokens",
    "model.max_tokens",
    "namespace_import",
    "openai-responses-v1",
    "output_tokens_details",
    "overloaded_error",
    "parser_unavailable",
    "permission_error",
    "prompt_cache_hit_tokens",
    "prompt_cache_miss_tokens",
    "prompt_tokens_details",
    "rate_limit_error",
    "rate_limit_exceeded",
    "reasoning.encrypted",
    "reasoning.summary",
    "reasoning_content",
    "reasoning_details",
    "reasoning_effort",
    "reasoning_tokens",
    "redacted_thinking",
    "rejected_prediction_tokens",
    "sandbox.bwrap_path",
    "source_unreadable",
    "truncated_fields",
    "unparsed_exports",
    "unreadable_directories",
    "unreadable_files",
    "unresolved_import",
    "upstream_inference_completions_cost",
    "upstream_inference_cost",
    "upstream_inference_prompt_cost",
    "xai-responses-v1",
];

/// Whether `text` is one of the [`PROTOCOL_WORDS`] or a part of one: masking it would rewrite the
/// word itself (a masked `reasoning_detail` turns the key `reasoning_details` into `[redacted]s`). A
/// protocol word inside a longer credential is no such case: that credential is masked as a whole.
pub fn is_protocol_text(text: &str) -> bool {
    PROTOCOL_WORDS.iter().any(|word| word.contains(text))
}

/// Holds the number of the descriptor the credentials arrive on; never a credential itself.
pub const FD_VAR: &str = "ADER_CREDENTIALS_FD";

static HELD: OnceLock<Handover> = OnceLock::new();

/// A validated handover: every name once, from the allowed names, every value UTF-8. The
/// provider's lookup ([`var`]) and the redactor's secret list ([`vars`]) both read this one map,
/// so they cannot disagree about a name that was given twice.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Handover {
    entries: Vec<(String, String)>,
}

impl Handover {
    /// `NAME=value` entries, each ended by a NUL byte; an empty input is no credentials. A last
    /// entry without its NUL (a writer that died half way), an entry that is not `NAME=value`, a
    /// name outside [`CREDENTIAL_VARS`] and [`HANDOVER_OTHER`], a name given twice and a value
    /// that is not UTF-8 are errors: a partial or ambiguous handover must not pass for a complete
    /// one. Empty entries (a bare NUL) are skipped, as the shell parsers do.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.last().is_some_and(|&b| b != 0) {
            return Err("the credential entries end in the middle of an entry".into());
        }
        let mut entries: Vec<(String, String)> = Vec::new();
        for raw in bytes.split(|&b| b == 0).filter(|e| !e.is_empty()) {
            let entry = std::str::from_utf8(raw).map_err(|_| "a credential entry is not UTF-8".to_owned())?;
            let (name, value) =
                entry.split_once('=').ok_or_else(|| "a credential entry is not NAME=value".to_owned())?;
            if !CREDENTIAL_VARS.contains(&name) && !HANDOVER_OTHER.contains(&name) {
                // The name is not quoted: an entry that is refused may be anything, a credential included.
                return Err("an entry names a variable a handover may not carry".to_owned());
            }
            if entries.iter().any(|(n, _)| n == name) {
                return Err(format!("`{name}` is given twice"));
            }
            entries.push((name.to_owned(), value.to_owned()));
        }
        Ok(Self { entries })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }
}

/// Reads the descriptor `fd` to its end and holds what it carried for [`var`] and [`vars`].
///
/// Only an anonymous pipe is accepted (`/proc/self/fd/N` reads `pipe:[inode]`): a regular file or
/// memfd could be read again from its start by every program that inherits the descriptor, whereas
/// a pipe that was read to its end holds nothing for them; and reopening a named FIFO through
/// `/proc` waits for a writer, so one would hang the run. Closing a descriptor by number, or marking it close-on-exec, needs `unsafe`
/// in every API available here (`rustix::io::close`, `BorrowedFd::borrow_raw`), which the
/// workspace forbids; so the drained pipe stays open and, being empty with its writer gone,
/// gives its heirs zero bytes. Reached through `/proc/self/fd`.
pub fn install_from_fd(fd: i32) -> Result<(), String> {
    let path = format!("/proc/self/fd/{fd}");
    let target = std::fs::read_link(&path)
        .map_err(|e| format!("cannot look at the credential descriptor {fd}: {e}"))?;
    if !target.to_string_lossy().starts_with("pipe:") {
        return Err(format!(
            "the credential descriptor {fd} must be an anonymous pipe, not a file that can be read again \
             or a named FIFO (reopening one waits for a writer)"
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .and_then(|mut f| f.read_to_end(&mut bytes))
        .map_err(|e| format!("cannot read the credential descriptor {fd}: {e}"))?;
    install(Handover::parse(&bytes)?)
}

/// Holds `handover`; only the first call can.
pub fn install(handover: Handover) -> Result<(), String> {
    HELD.set(handover).map_err(|_| "the credentials were already installed".to_owned())
}

/// The value of `name`: a held credential first, then the environment.
pub fn var(name: &str) -> Option<String> {
    HELD.get().and_then(|held| held.get(name).map(str::to_owned)).or_else(|| std::env::var(name).ok())
}

/// The environment of this process and the held credentials.
pub fn vars() -> Vec<(OsString, OsString)> {
    let held =
        HELD.get().into_iter().flat_map(|h| h.entries()).map(|(n, v)| (OsString::from(n), OsString::from(v)));
    std::env::vars_os().chain(held).collect()
}

/// Whether an environment variable name looks like it holds a secret
/// (contains `KEY`, `TOKEN`, `SECRET` or `PASSWORD`, case-insensitive).
pub fn is_secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|word| upper.contains(word))
}

/// Whether a child process must not inherit the variable: it looks like a secret, or it is a
/// provider endpoint or credential (the `ANTHROPIC_`, `OPENAI_` and `OPENROUTER_` families) or a
/// proxy setting that ader's own connection uses.
pub fn is_private_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    is_secret_name(name)
        || upper == FD_VAR
        || ["ANTHROPIC_", "OPENAI_", "OPENROUTER_"].iter().any(|p| upper.starts_with(p))
        || ["ALL_PROXY", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"].contains(&upper.as_str())
}

/// Every value text that comes from the provider has to be cleaned of, each also trimmed: the
/// values of the credential variables and of the secret-looking ones, from the held handover and
/// from the environment alike (a variable the handover supersedes is still in the environment, and
/// still a secret). Values that masking would not touch (shorter than [`MIN_CREDENTIAL_BYTES`], or
/// part of a protocol word) are left out.
pub fn masking_values() -> Vec<String> {
    let mut out = Vec::new();
    for (name, value) in vars() {
        let (Some(name), Ok(value)) = (name.to_str(), value.into_string()) else { continue };
        if !(CREDENTIAL_VARS.contains(&name) || is_secret_name(name)) {
            continue;
        }
        for v in [value.trim().to_owned(), value] {
            if v.len() >= MIN_CREDENTIAL_BYTES && !is_protocol_text(&v) && !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out
}

/// Refuses the credential `value` of `name` when it (trimmed) is shorter than
/// [`MIN_CREDENTIAL_BYTES`] or is one of the [`PROTOCOL_WORDS`]. A blank value counts as unset.
pub fn check_key(name: &str, value: &str) -> Result<(), String> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(());
    }
    if v.len() < MIN_CREDENTIAL_BYTES {
        return Err(format!(
            "{name} must be at least {MIN_CREDENTIAL_BYTES} bytes: ader masks the key in everything it writes, \
             and a shorter value would mask ordinary text; for a keyless local server leave {name} unset, \
             and unset the variable of a provider you do not use"
        ));
    }
    if is_protocol_text(v) {
        return Err(format!(
            "{name} is, or is part of, a word ader or the providers use as structure, which masking would rewrite; use another key"
        ));
    }
    Ok(())
}

/// Refuses every configured credential variable, of any provider, active or not.
pub fn check_lengths(get: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    CREDENTIAL_VARS.iter().try_for_each(|name| get(name).map_or(Ok(()), |v| check_key(name, &v)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(h: &Handover) -> Vec<(&str, &str)> {
        h.entries().iter().map(|(n, v)| (n.as_str(), v.as_str())).collect()
    }

    #[test]
    fn entries_are_nul_terminated_name_value_pairs() {
        let h = Handover::parse(b"OPENAI_API_KEY=x y\nz\0ANTHROPIC_BASE_URL=\0\0").unwrap();
        assert_eq!(pairs(&h), [("OPENAI_API_KEY", "x y\nz"), ("ANTHROPIC_BASE_URL", "")]);
        assert!(Handover::parse(b"").unwrap().entries().is_empty());
        assert!(Handover::parse(b"\0").unwrap().entries().is_empty());
    }

    #[test]
    fn a_partial_ambiguous_or_foreign_handover_is_an_error() {
        for bad in [
            &b"OPENAI_API_KEY=1"[..],
            b"OPENAI_API_KEY=1\0NO_PROXY=2",
            b"=1\0",
            b"novalue\0",
            b"OPENAI_API_KEY=\xff\0",
            b"OPENAI_API_KEY=1\0OPENAI_API_KEY=2\0",
            b"PATH=/bin\0",
            b"LD_PRELOAD=/x\0",
            b"openai_api_key=1\0",
        ] {
            assert!(Handover::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_lookup_and_the_secret_list_read_one_validated_map() {
        let h = Handover::parse(b"OPENAI_API_KEY=first-value-0123456\0HTTPS_PROXY=http://p:1\0").unwrap();
        // Every name once: what the provider looks up is what the redactor is given.
        for (name, value) in h.entries() {
            assert_eq!(h.get(name), Some(value.as_str()));
        }
        let mut names: Vec<&str> = h.entries().iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), h.entries().len());
        // The twin that would have made them differ is refused.
        assert!(Handover::parse(b"OPENAI_API_KEY=first-value-0123456\0OPENAI_API_KEY=second-value-012345\0")
            .is_err());
    }

    #[test]
    fn every_configured_credential_of_every_provider_is_checked() {
        let get = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
        };
        assert!(check_lengths(&get(&[("OPENAI_API_KEY", "abcdefghijklmnop"), ("ANTHROPIC_API_KEY", "  ")]))
            .is_ok());
        for var in CREDENTIAL_VARS {
            let pairs: &'static [(&str, &str)] = Box::leak(Box::new([(var, " abcdefghijklmno\n")]));
            let e = check_lengths(&get(pairs)).unwrap_err();
            assert!(e.contains(var) && e.contains("at least 16 bytes") && !e.contains("abcdefghij"), "{e}");
        }
    }

    #[test]
    fn a_credential_inside_a_protocol_word_is_refused_and_a_word_inside_a_credential_is_not() {
        // Masking "reasoning_detail" would turn the key "reasoning_details" into "[redacted]s".
        for word in PROTOCOL_WORDS {
            for part in [&word[..MIN_CREDENTIAL_BYTES], &word[word.len() - MIN_CREDENTIAL_BYTES..]] {
                let e = check_key("OPENAI_API_KEY", part).unwrap_err();
                assert!(e.contains("OPENAI_API_KEY") && !e.contains(part), "{part}: {e}");
            }
        }
        // The other way round the credential is what gets masked, and the bare word stays alone.
        assert!(check_key("OPENAI_API_KEY", "sk-reasoning_details-0123").is_ok());
        assert!(is_protocol_text("reasoning_details") && !is_protocol_text("sk-reasoning_details-0123"));
    }

    #[test]
    fn a_credential_equal_to_a_protocol_word_is_refused() {
        for word in PROTOCOL_WORDS {
            let e = check_key("OPENAI_API_KEY", word).unwrap_err();
            assert!(e.contains("OPENAI_API_KEY") && !e.contains(word), "{e}");
        }
        assert!(
            PROTOCOL_WORDS.iter().all(|w| w.len() >= MIN_CREDENTIAL_BYTES),
            "shorter words need no entry"
        );
    }

    #[test]
    fn the_kit_lists_the_same_names() {
        let sh = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../evals/spike0/lib/handover.sh"
        ))
        .expect("evals/spike0/lib/handover.sh");
        let line = sh.lines().find(|l| l.starts_with("HANDOVER_NAMES=(")).expect("HANDOVER_NAMES");
        let mut kit: Vec<&str> =
            line.trim_start_matches("HANDOVER_NAMES=(").trim_end_matches(')').split(' ').collect();
        let mut ours: Vec<&str> = CREDENTIAL_VARS.iter().chain(HANDOVER_OTHER.iter()).copied().collect();
        kit.sort_unstable();
        ours.sort_unstable();
        assert_eq!(kit, ours);
    }
}
