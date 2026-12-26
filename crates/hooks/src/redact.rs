//! Secret redaction for host-call results.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use serde_json::{Number, Value};

/// Replacement text for a redacted secret.
pub const MARKER: &str = "[redacted]";

/// The credential minimum and variable names live in one place, `ader_credentials`, which the
/// providers use too: they refuse a key shorter than the redactor masks.
///
/// One rule for every secret, provider credential or heuristic (a variable named like a key):
/// a value is masked only if it has at least [`MIN_CREDENTIAL_BYTES`] bytes and is not one of
/// the [`ader_credentials::PROTOCOL_WORDS`]. A shorter value would mask ordinary text and the words of ader's own
/// records; a heuristic secret shorter than that (a `DEMO_TOKEN=abc123`) is not masked at all.
pub use ader_credentials::{CREDENTIAL_VARS, MIN_CREDENTIAL_BYTES};

/// The longest text a JSON number is written as.
const MAX_NUMBER_TEXT: usize = 32;

/// Replaces known secret strings in any string of a JSON value.
///
/// Equality compares the secret sets, so a catalog can tell whether it was sanitized for the same
/// secrets a task redacts.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Redactor {
    /// Longest first, so a secret that contains another one is replaced as a whole.
    secrets: Vec<String>,
    /// Whether some secret could occur in a number's text, so numbers need checking at all.
    numeric: bool,
}

// The secrets must not reach a log through `{:?}` of a struct that holds a redactor.
impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Redactor({} secrets)", self.secrets.len())
    }
}

/// Two object keys of a value became equal once their secrets were replaced, so one entry
/// replaced the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyCollision;

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        Self::with_credentials(secrets, [])
    }

    /// Both lists follow the one rule at [`MIN_CREDENTIAL_BYTES`]; they differ only in where the
    /// values come from.
    pub fn with_credentials(
        secrets: impl IntoIterator<Item = String>,
        credentials: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut secrets: Vec<String> = secrets
            .into_iter()
            .chain(credentials)
            .filter(|s| s.len() >= MIN_CREDENTIAL_BYTES && !ader_credentials::is_protocol_text(s))
            .collect();
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        let numeric = secrets.iter().any(|s| {
            s.len() <= MAX_NUMBER_TEXT && s.bytes().all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
        });
        Self { secrets, numeric }
    }

    /// This redactor with more secrets, by the same rule.
    #[must_use]
    pub fn plus(&self, secrets: &[String]) -> Self {
        Self::new(self.secrets.iter().chain(secrets).cloned())
    }

    /// Every secret occurrence replaced; occurrences that overlap or touch (two credentials that
    /// share bytes, a key twice in a row) become one [`MARKER`], so no fragment of either survives.
    pub fn redact_str<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let ranges = self.match_ranges(text);
        if ranges.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut pos = 0;
        for r in ranges {
            out.push_str(&text[pos..r.start]);
            out.push_str(MARKER);
            pos = r.end;
        }
        out.push_str(&text[pos..]);
        Cow::Owned(out)
    }

    /// The merged byte ranges of all occurrences of all secrets in `window`.
    fn byte_ranges(&self, window: &[u8]) -> Vec<Range<usize>> {
        let mut hits: Vec<Range<usize>> = Vec::new();
        for secret in &self.secrets {
            let needle = secret.as_bytes();
            for at in occurrences(window, needle) {
                hits.push(at..at + needle.len());
            }
        }
        hits.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(hits.len());
        for hit in hits {
            match merged.last_mut() {
                Some(last) if hit.start <= last.end => last.end = last.end.max(hit.end),
                _ => merged.push(hit),
            }
        }
        merged
    }

    /// The byte ranges of all occurrences of all secrets in `text` (each secret also where it
    /// overlaps itself), merged where they overlap or touch.
    fn match_ranges(&self, text: &str) -> Vec<Range<usize>> {
        let mut hits: Vec<Range<usize>> = Vec::new();
        for secret in &self.secrets {
            let mut from = 0;
            while let Some(at) = text[from..].find(secret.as_str()) {
                let start = from + at;
                hits.push(start..start + secret.len());
                from = start + text[start..].chars().next().map_or(1, char::len_utf8);
            }
        }
        hits.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(hits.len());
        for hit in hits {
            match merged.last_mut() {
                Some(last) if hit.start <= last.end => last.end = last.end.max(hit.end),
                _ => merged.push(hit),
            }
        }
        merged
    }

    /// Length in bytes of the longest secret; 0 when there are none.
    pub fn max_secret_len(&self) -> usize {
        self.secrets.first().map_or(0, String::len)
    }

    /// `window[part]` with every byte range that overlaps a secret occurrence replaced by
    /// [`MARKER`] (one marker per merged range). Occurrences are searched in all of `window`,
    /// so a secret that starts before `part` or ends after it is hidden too: pass a window
    /// widened by `max_secret_len() - 1` bytes on each side. `None` when nothing overlaps.
    pub fn redact_part(&self, window: &[u8], part: Range<usize>) -> Option<Vec<u8>> {
        let mut hits: Vec<Range<usize>> = Vec::new();
        for secret in &self.secrets {
            let needle = secret.as_bytes();
            for at in occurrences(window, needle) {
                let (start, end) = (at.max(part.start), (at + needle.len()).min(part.end));
                if start < end {
                    hits.push(start..end);
                }
            }
        }
        if hits.is_empty() {
            return None;
        }
        hits.sort_by_key(|r| r.start);
        let mut out = Vec::with_capacity(part.len());
        let mut pos = part.start;
        let mut hits = hits.into_iter().peekable();
        while let Some(mut hit) = hits.next() {
            while let Some(next) = hits.next_if(|n| n.start <= hit.end) {
                hit.end = hit.end.max(next.end);
            }
            out.extend_from_slice(&window[pos..hit.start]);
            out.extend_from_slice(MARKER.as_bytes());
            pos = hit.end;
        }
        out.extend_from_slice(&window[pos..part.end]);
        Some(out)
    }

    /// Whether any known secret occurs in `text`.
    pub fn contains_secret(&self, text: &str) -> bool {
        self.secrets.iter().any(|s| text.contains(s.as_str()))
    }

    /// Whether a number's text contains a secret, in either rendering a reader can see: serde's
    /// (`3.0986124e19`) and the one JavaScript's `String()` gives the same value
    /// (`30986124000000000000`), so a secret cannot hide in the difference.
    pub fn number_has_secret(&self, n: &Number) -> bool {
        self.numeric
            && (self.contains_secret(&n.to_string())
                || n.as_f64().is_some_and(|f| self.contains_secret(&js_number_text(f))))
    }

    /// Redacts every string inside `value`, object keys included, and every number whose text
    /// contains a secret (it becomes the string [`MARKER`]). Iterative: a value of any depth is safe.
    /// Keys that become equal replace one another; see [`Redactor::redact_value_checked`].
    pub fn redact_value(&self, value: &mut Value) {
        let _ = self.redact_value_checked(value);
    }

    /// Like [`Redactor::redact_value`], and says when redacting keys made two keys equal (a key
    /// named after a secret next to one literally named `[redacted]`). The value is redacted either
    /// way; a caller that hashes it can refuse such a value instead of depending on which key won.
    pub fn redact_value_checked(&self, value: &mut Value) -> Result<(), KeyCollision> {
        if self.secrets.is_empty() {
            return Ok(());
        }
        let mut collided = false;
        let mut stack = vec![value];
        while let Some(node) = stack.pop() {
            if let Value::Number(n) = node {
                if self.number_has_secret(n) {
                    *node = Value::String(MARKER.to_owned());
                }
                continue;
            }
            match node {
                Value::String(s) => {
                    if let Cow::Owned(redacted) = self.redact_str(s) {
                        *s = redacted;
                    }
                }
                Value::Array(items) => stack.extend(items.iter_mut()),
                Value::Object(map) => {
                    if map.keys().any(|k| self.contains_secret(k)) {
                        for (key, v) in std::mem::take(map) {
                            collided |= map.insert(self.redact_str(&key).into_owned(), v).is_some();
                        }
                    }
                    stack.extend(map.values_mut());
                }
                _ => {}
            }
        }
        if collided {
            Err(KeyCollision)
        } else {
            Ok(())
        }
    }
}

/// Masks streamed text. A secret can arrive split over several deltas, so the end of the text
/// that could still turn into (part of) a secret is held back until more text, or
/// [`StreamMasker::finish`], shows what it is. What is held back never exceeds the longest secret
/// minus one byte, plus any complete occurrence that touches it (it may merge with what follows).
pub struct StreamMasker {
    bytes: ByteMasker,
}

impl StreamMasker {
    pub fn new(redactor: &Redactor) -> Self {
        Self { bytes: ByteMasker::new(redactor) }
    }

    /// The part of the text so far that can no longer change, masked.
    pub fn push(&mut self, delta: &str) -> String {
        text(self.bytes.push(delta.as_bytes()))
    }

    /// Everything still held back, masked. The stream is over.
    pub fn finish(&mut self) -> String {
        text(self.bytes.finish())
    }
}

/// Every cut is made at the start of a secret or of a hold-back, both beginning a character, so
/// the bytes are valid UTF-8 whenever the input was.
fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// [`StreamMasker`] for bytes: the output of a program, written to a file piece by piece.
///
/// A run of touching occurrences is one marker. When the run reaches the held-back end it is not
/// kept whole: its marker is written at once and only the last bytes (those inside the hold-back
/// window) stay, remembered as already covered by that marker. What is retained is therefore
/// bounded by the longest secret, however long the run of adjacent occurrences gets.
pub struct ByteMasker {
    redactor: Redactor,
    pending: Vec<u8>,
    /// `Some(n)`: the first `n` bytes of `pending` are part of a run whose marker is already written
    /// (`Some(0)`: the run ends exactly where `pending` starts, so a match there still merges).
    covered: Option<usize>,
}

impl ByteMasker {
    pub fn new(redactor: &Redactor) -> Self {
        Self { redactor: redactor.clone(), pending: Vec::new(), covered: None }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        let cut = self.safe_cut();
        self.take(cut)
    }

    pub fn finish(&mut self) -> Vec<u8> {
        self.take(self.pending.len())
    }

    /// Where the bytes stop being final: before the longest end that begins a secret.
    fn safe_cut(&self) -> usize {
        let held = &self.pending;
        let mut cut = held.len();
        for secret in &self.redactor.secrets {
            let longest = secret.len().saturating_sub(1).min(held.len());
            for keep in (1..=longest).rev() {
                let start = held.len() - keep;
                if secret.as_bytes().starts_with(&held[start..]) {
                    cut = cut.min(start);
                    break;
                }
            }
        }
        cut
    }

    fn take(&mut self, cut: usize) -> Vec<u8> {
        if cut == 0 {
            return Vec::new();
        }
        let held = &self.pending;
        let mut runs = self.redactor.byte_ranges(held);
        if let Some(n) = self.covered {
            // The carried prefix joins every range it covers or touches, not just the first.
            runs.insert(0, 0..n);
            let mut merged: Vec<Range<usize>> = Vec::with_capacity(runs.len());
            for run in runs {
                match merged.last_mut() {
                    Some(last) if run.start <= last.end => last.end = last.end.max(run.end),
                    _ => merged.push(run),
                }
            }
            runs = merged;
        }
        let mut out = Vec::with_capacity(cut);
        let mut pos = 0;
        let mut covered = None;
        for run in runs {
            if run.start >= cut {
                break;
            }
            out.extend_from_slice(&held[pos..run.start]);
            if !(run.start == 0 && self.covered.is_some()) {
                out.extend_from_slice(MARKER.as_bytes());
            }
            pos = run.end.min(cut);
            if run.end >= cut {
                covered = Some(run.end - cut);
            }
        }
        out.extend_from_slice(&held[pos..cut]);
        self.pending.drain(..cut);
        self.covered = covered;
        out
    }
}

/// Every start of `needle` in `window`, overlapping ones included. Skips to the next byte equal to the
/// needle's first one before comparing, so the long output of a program (the spill path masks up to
/// 64 MiB per call) is not compared at every offset for every secret.
fn occurrences<'a>(window: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let (first, last_start) = match needle.first() {
        Some(&b) if window.len() >= needle.len() => (b, window.len() - needle.len()),
        _ => (0, usize::MAX),
    };
    let mut from = 0;
    std::iter::from_fn(move || {
        while last_start != usize::MAX && from <= last_start {
            let at = from + window[from..=last_start].iter().position(|&b| b == first)?;
            from = at + 1;
            if &window[at..at + needle.len()] == needle {
                return Some(at);
            }
        }
        None
    })
}

/// `Number.prototype.toString()` of a finite double: the shortest digits that round-trip, plain
/// below 1e21 and above 1e-7, else with an exponent (ECMA-262 `Number::toString`).
fn js_number_text(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    // Rust's `{:e}` gives the shortest round-trip digits: `d.ddde<exp>`.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = digits.len() as i32;
    let n = exponent.parse::<i32>().unwrap_or(0) + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let exp = format!("e{}{}", if e < 0 { '-' } else { '+' }, e.abs());
        if k == 1 {
            format!("{digits}{exp}")
        } else {
            format!("{}.{}{exp}", &digits[..1], &digits[1..])
        }
    };
    format!("{sign}{body}")
}

/// Whether a child process must not inherit the variable: it looks like a secret, or it is a
/// provider endpoint or credential (the `ANTHROPIC_`, `OPENAI_` and `OPENROUTER_` families) or a
/// proxy setting that ader's own connection uses.
pub fn is_private_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    is_secret_name(name)
        || upper == ader_credentials::FD_VAR
        || ["ANTHROPIC_", "OPENAI_", "OPENROUTER_"].iter().any(|p| upper.starts_with(p))
        || ["ALL_PROXY", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"].contains(&upper.as_str())
}

pub use ader_credentials::is_secret_name;

/// The values of the secret-looking variables among `vars`, each also in its whitespace-trimmed
/// form: a key set with a trailing newline is sent trimmed, so the untrimmed value never matches.
fn secret_values(vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Vec<String> {
    let mut out = Vec::new();
    for (name, value) in vars {
        let (Some(name), Ok(value)) = (name.to_str(), value.into_string()) else { continue };
        if !is_secret_name(name) {
            continue;
        }
        if value.trim() != value {
            out.push(value.trim().to_owned());
        }
        out.push(value);
    }
    out
}

/// The values of the provider credential variables among `vars`, each also trimmed.
pub fn credential_values(
    vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (name, value) in vars {
        let (Some(name), Ok(value)) = (name.to_str(), value.into_string()) else { continue };
        if CREDENTIAL_VARS.contains(&name) {
            out.push(value.trim().to_owned());
            out.push(value);
        }
    }
    out
}

/// The provider credentials of this process, for [`Redactor::with_credentials`].
pub fn env_credentials() -> Vec<String> {
    credential_values(ader_credentials::vars().into_iter())
}

/// Values of the secret-looking variables of this process.
pub fn env_secrets() -> Vec<String> {
    secret_values(ader_credentials::vars().into_iter())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn replaces_in_nested_strings_and_ignores_short_secrets() {
        let r = Redactor::new(["supersecret-1-0123456789".to_string(), "short".to_string()]);
        let mut v = json!({"a": "x supersecret-1-0123456789 y supersecret-1-0123456789", "b": ["short", {"c": "supersecret-1-0123456789"}], "n": 3});
        r.redact_value(&mut v);
        assert_eq!(v, json!({"a": "x [redacted] y [redacted]", "b": ["short", {"c": "[redacted]"}], "n": 3}));
    }

    #[test]
    fn secrets_from_the_environment_include_their_trimmed_form() {
        let vars = [("OPENAI_API_KEY", "  sk-secret-value-123\n"), ("PATH", "/bin")]
            .map(|(k, v)| (k.into(), v.into()));
        let secrets = secret_values(vars.into_iter());
        let r = Redactor::new(secrets);
        assert_eq!(r.redact_str("echo sk-secret-value-123 end"), "echo [redacted] end");
        assert_eq!(r.redact_str("/bin"), "/bin");
    }

    #[test]
    fn redacts_object_keys_at_every_depth() {
        let r = Redactor::new(["supersecret-1-0123456789".to_string()]);
        let mut v = json!({"supersecret-1-0123456789": 1, "a": {"x-supersecret-1-0123456789": [{"supersecret-1-0123456789": 2}]}});
        r.redact_value(&mut v);
        assert_eq!(v, json!({"[redacted]": 1, "a": {"x-[redacted]": [{"[redacted]": 2}]}}));
    }

    #[test]
    fn longer_secret_wins_over_contained_one() {
        let r =
            Redactor::new(["abcdefgh-0123456789".to_string(), "abcdefgh-0123456789-and-more".to_string()]);
        assert_eq!(r.redact_str("abcdefgh-0123456789-and-more"), "[redacted]");
    }

    #[test]
    fn secret_names_are_case_insensitive() {
        for name in ["API_KEY", "github_token", "MySecret", "DB_PASSWORD"] {
            assert!(is_secret_name(name), "{name}");
        }
        assert!(!is_secret_name("PATH"));
    }
}

#[cfg(test)]
mod part_tests {
    use super::*;

    fn r() -> Redactor {
        Redactor::new(["SECRET-VALUE-0123456789".to_string()])
    }

    #[test]
    fn redact_part_hides_secret_fragments_at_both_edges() {
        // The secret is at 2..25.
        let window = b"xxSECRET-VALUE-0123456789yy";
        // Part starts inside the secret: the fragment is replaced.
        assert_eq!(r().redact_part(window, 8..27).unwrap(), b"[redacted]yy");
        // Part ends inside the secret.
        assert_eq!(r().redact_part(window, 0..6).unwrap(), b"xx[redacted]");
        // Part around the whole secret: one marker.
        assert_eq!(r().redact_part(window, 0..27).unwrap(), b"xx[redacted]yy");
        // No overlap with the part.
        assert_eq!(r().redact_part(window, 25..27), None);
        assert_eq!(r().max_secret_len(), 23);
    }

    #[test]
    fn overlapping_occurrences_merge_into_one_marker() {
        let r = Redactor::new(["abcabcab-0123456789".to_string()]);
        assert_eq!(r.redact_part(b"abcabcab-0123456789cab", 0..11).unwrap(), b"[redacted]");
    }
}

#[cfg(test)]
mod value_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn numbers_that_contain_a_secret_are_redacted() {
        let r = Redactor::new(["1234567890123456".to_string()]);
        let mut v = json!({"a": 1234567890123456u64, "b": [12345678901234567u64, 12345678, 1.5], "c": true});
        r.redact_value(&mut v);
        assert_eq!(v, json!({"a": "[redacted]", "b": ["[redacted]", 12345678, 1.5], "c": true}));
    }

    #[test]
    fn a_very_deep_value_is_redacted_without_recursion() {
        let r = Redactor::new(["supersecret-1-0123456789".to_string()]);
        let found = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut deep = json!("supersecret-1-0123456789");
                for i in 0..50_000 {
                    deep = if i % 2 == 0 {
                        Value::Array(vec![deep])
                    } else {
                        // Not `json!`: it serializes (recursively) what it is given.
                        Value::Object([("k".to_owned(), deep)].into_iter().collect())
                    };
                }
                r.redact_value(&mut deep);
                // Taken apart by hand: the default drop of a value this deep is recursive too.
                let mut stack = vec![deep];
                let mut found = false;
                while let Some(v) = stack.pop() {
                    match v {
                        Value::Array(a) => stack.extend(a),
                        Value::Object(m) => stack.extend(m.into_iter().map(|(_, v)| v)),
                        Value::String(s) => found = s == "[redacted]",
                        _ => {}
                    }
                }
                found
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(found);
    }

    #[test]
    fn keys_that_collide_once_redacted_are_reported() {
        let r = Redactor::new(["supersecret-1-0123456789".to_string()]);
        let mut v = json!({"supersecret-1-0123456789": 1, "[redacted]": 2});
        assert_eq!(r.redact_value_checked(&mut v), Err(KeyCollision));
        let mut v = json!({"supersecret-1-0123456789": 1, "other": 2});
        assert_eq!(r.redact_value_checked(&mut v), Ok(()));
    }
}

#[cfg(test)]
mod number_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_number_is_checked_in_serdes_and_in_javascripts_rendering() {
        // Past u64, serde keeps a double and prints `3.0986124e19`; a script's `String()` shows
        // the digits.
        let big: Value = serde_json::from_str("30986124000000000000").unwrap();
        assert_eq!(big.to_string(), "3.0986124e+19");
        let r = Redactor::new(["30986124000000000000".to_string()]);
        let mut v = json!({ "n": big, "ok": 1.5 });
        r.redact_value(&mut v);
        assert_eq!(v, json!({"n": "[redacted]", "ok": 1.5}));
        // The exponent form a script shows too.
        let r = Redactor::new(["1.2345678901234e+300".to_string()]);
        let mut v: Value = serde_json::from_str("[1.2345678901234e300, 15]").unwrap();
        r.redact_value(&mut v);
        assert_eq!(v, json!(["[redacted]", 15]));
    }

    #[test]
    fn javascript_number_text_follows_number_to_string() {
        for (value, text) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (-12.5, "-12.5"),
            (3.0986124e19, "30986124000000000000"),
            (1e21, "1e+21"),
            (1.5e300, "1.5e+300"),
            (123456789012345680000.0, "123456789012345680000"),
            (0.000001, "0.000001"),
            (1e-7, "1e-7"),
            (1.25e-9, "1.25e-9"),
            (0.5, "0.5"),
        ] {
            assert_eq!(js_number_text(value), text, "{value}");
        }
    }
}

#[cfg(test)]
mod credential_tests {
    use ader_credentials::PROTOCOL_WORDS;
    use serde_json::json;

    use super::*;

    const KEY_A: &str = "sk-live-aaaaaaaaaaaa";
    const KEY_B: &str = "or-live-bbbbbbbbbbbb";

    #[test]
    fn a_configured_credential_is_masked_from_the_minimum_length_on() {
        assert_eq!(MIN_CREDENTIAL_BYTES, 16);
        let sixteen = "k".repeat(16);
        let fifteen = "k".repeat(15);
        let r = Redactor::with_credentials([], [sixteen.clone(), fifteen.clone()]);
        let mut v = json!({"a": format!("x {sixteen} y"), "n": 5});
        r.redact_value(&mut v);
        assert_eq!(v, json!({"a": "x [redacted] y", "n": 5}));
        assert_eq!(r.redact_str(&fifteen), fifteen);
        assert_eq!(r.redact_part(format!("..{sixteen}..").as_bytes(), 0..20).unwrap(), b"..[redacted]..");
    }

    #[test]
    fn heuristic_secrets_follow_the_same_minimum_and_protocol_words_are_never_masked() {
        let r =
            Redactor::with_credentials(["short".to_owned(), "DEMO-abc123".to_owned()], ["abc".to_owned()]);
        assert_eq!(r.redact_str("abc short DEMO-abc123"), "abc short DEMO-abc123");
        let long_enough = "demo-secret-0123456789";
        let words: Vec<String> = PROTOCOL_WORDS.iter().map(|w| (*w).to_owned()).collect();
        let r = Redactor::with_credentials(words.clone(), [long_enough.to_owned()]);
        for word in &words {
            assert_eq!(r.redact_str(word), word.as_str(), "{word}");
        }
        assert_eq!(r.redact_str(long_enough), MARKER);
    }

    #[test]
    fn a_secret_that_is_part_of_a_protocol_word_is_never_masked() {
        let r =
            Redactor::with_credentials(["reasoning_detail".to_owned()], ["invalid_request_erro".to_owned()]);
        let mut v = json!({"reasoning_details": [], "type": "invalid_request_error"});
        let before = v.clone();
        r.redact_value(&mut v);
        assert_eq!(v, before);
        // A longer credential that merely contains a word is still masked.
        let r = Redactor::with_credentials([], ["sk-reasoning_details-0123".to_owned()]);
        assert_eq!(
            r.redact_str("a sk-reasoning_details-0123 b reasoning_details"),
            "a [redacted] b reasoning_details"
        );
    }

    #[test]
    fn a_credential_used_as_a_key_is_masked_and_ader_s_own_words_are_not() {
        let r = Redactor::with_credentials([], [KEY_A.to_owned()]);
        let mut v = json!({
            "type": "tool_use",
            "input": {KEY_A: 1, "reasoning_details": [{"type": "reasoning.text"}]},
            "text": format!("x {KEY_A} y"),
        });
        r.redact_value(&mut v);
        assert_eq!(
            v,
            json!({"type": "tool_use", "input": {"[redacted]": 1, "reasoning_details": [{"type": "reasoning.text"}]},
                   "text": "x [redacted] y"})
        );
    }

    #[test]
    fn bytes_are_masked_at_every_split_like_text() {
        let r = Redactor::with_credentials([], [OVER_A.to_owned(), OVER_B.to_owned()]);
        let input = format!("<{OVER_A}{}> and \u{e9} {OVER_B}!", &OVER_B[1..]);
        let whole = r.redact_str(&input).into_owned();
        for at in 0..=input.len() {
            let mut mask = ByteMasker::new(&r);
            let mut out = mask.push(&input.as_bytes()[..at]);
            out.extend(mask.push(&input.as_bytes()[at..]));
            out.extend(mask.finish());
            assert_eq!(String::from_utf8(out).unwrap(), whole, "split {at}");
        }
    }

    #[test]
    fn a_long_run_of_touching_occurrences_is_one_marker_and_holds_back_a_bounded_tail() {
        let secret = "a".repeat(16);
        let r = Redactor::new([secret.clone()]);
        let mut mask = ByteMasker::new(&r);
        let mut out = Vec::new();
        let mut most_held = 0;
        for _ in 0..4096 {
            out.extend(mask.push(secret.as_bytes()));
            most_held = most_held.max(mask.pending.len());
        }
        out.extend(mask.push(b"tail"));
        out.extend(mask.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "[redacted]tail");
        assert!(most_held <= 2 * secret.len(), "held {most_held} bytes");
    }

    #[test]
    fn touching_occurrences_merge_at_every_split() {
        let secret = "a".repeat(16);
        let r = Redactor::new([secret]);
        let input = format!("x{}y{}", "a".repeat(40), "a".repeat(16));
        let whole = r.redact_str(&input).into_owned();
        for first in 0..=input.len() {
            for second in first..=input.len() {
                let mut mask = ByteMasker::new(&r);
                let mut out = mask.push(&input.as_bytes()[..first]);
                out.extend(mask.push(&input.as_bytes()[first..second]));
                out.extend(mask.push(&input.as_bytes()[second..]));
                out.extend(mask.finish());
                assert_eq!(String::from_utf8(out).unwrap(), whole, "splits {first} {second}");
            }
        }
    }

    fn stream_at(r: &Redactor, input: &[u8], cuts: &[usize]) -> Vec<u8> {
        let mut mask = ByteMasker::new(r);
        let mut out = Vec::new();
        let mut from = 0;
        for &c in cuts {
            out.extend(mask.push(&input[from..c]));
            from = c;
        }
        out.extend(mask.push(&input[from..]));
        out.extend(mask.finish());
        out
    }

    #[test]
    fn a_carried_run_merges_with_every_range_it_covers_or_touches() {
        // The carried prefix of one secret reaches over later matches of the others.
        let a = "a".repeat(16);
        let r = Redactor::new([a.clone(), format!("z{a}X{a}"), format!("{a}X{a}y")]);
        let input = format!("z{a}X{a}");
        let whole = r.redact_str(&input).into_owned();
        for cut in 0..=input.len() {
            let out = stream_at(&r, input.as_bytes(), &[cut]);
            assert_eq!(String::from_utf8(out).unwrap(), whole, "cut {cut}");
        }
    }

    /// Random sets of overlapping secrets and short streams, every way of cutting each stream in
    /// three: nothing panics, no secret byte is left, and the result is the one-shot redaction.
    #[test]
    fn streaming_equals_one_shot_for_overlapping_secrets_at_every_chunking() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let block = "a".repeat(MIN_CREDENTIAL_BYTES);
        let piece = |n: usize| match n {
            0 | 1 => block.clone(),
            2 => "X".to_owned(),
            3 => "z".to_owned(),
            4 => "y".to_owned(),
            _ => "a".repeat(1 + n % 7),
        };
        for _ in 0..300 {
            let count = 1 + next(4);
            let secrets: Vec<String> = (0..count)
                .map(|_| {
                    let mut secret = block.clone();
                    for _ in 0..next(4) {
                        let at = next(2) * secret.len();
                        secret.insert_str(at, &piece(next(5)));
                    }
                    secret
                })
                .collect();
            let r = Redactor::new(secrets.clone());
            // Half of the pieces are whole secrets, so matches abut and overlap.
            let input: String = (0..2 + next(3))
                .map(|_| if next(2) == 0 { secrets[next(secrets.len())].clone() } else { piece(next(9)) })
                .collect();
            let whole = r.redact_str(&input).into_owned();
            assert!(!secrets.iter().any(|s| whole.contains(s.as_str())));
            for first in 0..=input.len() {
                for second in first..=input.len() {
                    let out = stream_at(&r, input.as_bytes(), &[first, second]);
                    let out = String::from_utf8(out).unwrap();
                    assert_eq!(out, whole, "{secrets:?} {input} cuts {first} {second}");
                }
            }
        }
    }

    fn streamed(r: &Redactor, deltas: &[&str]) -> (Vec<String>, String) {
        let mut mask = StreamMasker::new(r);
        let mut out: Vec<String> = deltas.iter().map(|d| mask.push(d)).collect();
        out.push(mask.finish());
        let all = out.concat();
        (out, all)
    }

    #[test]
    fn a_key_split_across_deltas_is_masked_at_every_split_point() {
        let r = Redactor::with_credentials([], [KEY_A.to_owned(), KEY_B.to_owned()]);
        let text = format!("use {KEY_A} and {KEY_B}, then {KEY_A}");
        for at in 0..=text.len() {
            if !text.is_char_boundary(at) {
                continue;
            }
            let (parts, all) = streamed(&r, &[&text[..at], &text[at..]]);
            assert_eq!(all, "use [redacted] and [redacted], then [redacted]", "split at {at}");
            for part in &parts {
                assert!(!part.contains("sk-live") && !part.contains("or-live"), "{part}");
            }
        }
        // One byte at a time.
        let bytes: Vec<String> = text.chars().map(String::from).collect();
        let refs: Vec<&str> = bytes.iter().map(String::as_str).collect();
        assert_eq!(streamed(&r, &refs).1, "use [redacted] and [redacted], then [redacted]");
    }

    // Two credentials that share bytes: the second starts with the last byte of the first.
    const OVER_A: &str = "Z12345678901234A";
    const OVER_B: &str = "Asecret-ending12";

    #[test]
    fn overlapping_and_adjacent_credentials_become_one_marker() {
        let r = Redactor::with_credentials([], [OVER_A.to_owned(), OVER_B.to_owned()]);
        let overlapping = format!("x {OVER_A}{} y", &OVER_B[1..]);
        assert_eq!(r.redact_str(&overlapping), "x [redacted] y");
        assert_eq!(r.redact_str(&format!("{OVER_A}{OVER_A}")), "[redacted]");
        assert_eq!(r.redact_str(&format!("{OVER_A} {OVER_B}")), "[redacted] [redacted]");
        // The same secret overlapping itself.
        let same = Redactor::with_credentials([], ["abababababababab".to_owned()]);
        assert_eq!(same.redact_str("abababababababababab!"), "[redacted]!");
    }

    #[test]
    fn overlapping_credentials_in_a_stream_leak_nothing_at_any_split() {
        let r = Redactor::with_credentials([], [OVER_A.to_owned(), OVER_B.to_owned()]);
        for text in [
            format!("<{OVER_A}{}>", &OVER_B[1..]),
            format!("<{OVER_A}{OVER_A}>"),
            format!("<{OVER_B}{OVER_A}{OVER_B}>"),
            format!("<{OVER_A}> <{OVER_B}>"),
        ] {
            let whole = r.redact_str(&text).into_owned();
            for at in 0..=text.len() {
                let (parts, all) = streamed(&r, &[&text[..at], &text[at..]]);
                assert_eq!(all, whole, "split {at} of {text}");
                assert!(
                    parts.iter().all(|p| !p.contains("secret-ending") && !p.contains("Z1234")),
                    "{parts:?}"
                );
            }
            // The probe of the review: the first credential, then the rest of the second one.
            let bytes: Vec<String> = text.chars().map(String::from).collect();
            let refs: Vec<&str> = bytes.iter().map(String::as_str).collect();
            assert_eq!(streamed(&r, &refs).1, whole, "{text}");
        }
    }

    #[test]
    fn streamed_text_without_a_secret_is_unchanged_and_the_tail_is_flushed() {
        let r = Redactor::with_credentials([], [KEY_A.to_owned()]);
        let (parts, all) = streamed(&r, &["héllo wörld ", "☃ and a sk-live-aaa"]);
        assert_eq!(all, "héllo wörld ☃ and a sk-live-aaa");
        assert!(parts.last().is_some_and(|p| !p.is_empty()), "the held-back tail comes out at the end");
        // Without secrets nothing is held back.
        let none = Redactor::default();
        let mut mask = StreamMasker::new(&none);
        assert_eq!(mask.push("abc"), "abc");
        assert_eq!(mask.finish(), "");
    }

    #[test]
    fn credentials_come_from_the_provider_variables_with_their_trimmed_form() {
        let vars = [
            ("OPENAI_API_KEY", " sk-live-aaaaaaaaaaaa\n"),
            ("OPENAI_COMPAT_API_KEY", "xy"),
            ("OPENROUTER_BASE_URL", "http://127.0.0.1:1/v1"),
            ("PATH", "/bin"),
        ]
        .map(|(k, v)| (k.into(), v.into()));
        let r = Redactor::with_credentials([], credential_values(vars.into_iter()));
        assert_eq!(
            r.redact_str("a sk-live-aaaaaaaaaaaa b xy http://127.0.0.1:1/v1"),
            "a [redacted] b xy http://127.0.0.1:1/v1"
        );
    }

    #[test]
    fn names_a_child_must_not_inherit() {
        for name in [
            "OPENAI_BASE_URL",
            "openai_base_url",
            "OPENROUTER_BASE_URL",
            "OPENAI_COMPAT_BASE_URL",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_FUTURE_SETTING",
            "ALL_PROXY",
            "all_proxy",
            "Https_Proxy",
            "no_proxy",
            "API_KEY",
        ] {
            assert!(is_private_env_name(name), "{name}");
        }
        for name in ["PATH", "HOME", "OPENAIX", "PROXY", "ADER_TEST_KEEP"] {
            assert!(!is_private_env_name(name), "{name}");
        }
    }
}
