//! Secret redaction for host-call results.

use std::borrow::Cow;
use std::ops::Range;

use serde_json::Value;

/// Replacement text for a redacted secret.
pub const MARKER: &str = "[redacted]";

/// Secrets shorter than this are ignored: redacting short strings would mangle ordinary text.
const MIN_SECRET_BYTES: usize = 8;

/// Replaces known secret strings in any string of a JSON value.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    /// Longest first, so a secret that contains another one is replaced as a whole.
    secrets: Vec<String>,
}

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut secrets: Vec<String> = secrets.into_iter().filter(|s| s.len() >= MIN_SECRET_BYTES).collect();
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        Self { secrets }
    }

    pub fn redact_str<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(text);
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = Cow::Owned(out.replace(secret.as_str(), MARKER));
            }
        }
        out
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
            for (at, candidate) in window.windows(needle.len()).enumerate() {
                let (start, end) = (at.max(part.start), (at + needle.len()).min(part.end));
                if start < end && candidate == needle {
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

    /// Redacts every string inside `value` (object keys are left alone).
    pub fn redact_value(&self, value: &mut Value) {
        if self.secrets.is_empty() {
            return;
        }
        match value {
            Value::String(s) => {
                if let Cow::Owned(redacted) = self.redact_str(s) {
                    *s = redacted;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.redact_value(v)),
            Value::Object(map) => map.values_mut().for_each(|v| self.redact_value(v)),
            _ => {}
        }
    }
}

/// Whether an environment variable name looks like it holds a secret
/// (contains `KEY`, `TOKEN`, `SECRET` or `PASSWORD`, case-insensitive).
pub fn is_secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|word| upper.contains(word))
}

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

/// Values of the secret-looking variables of this process.
pub fn env_secrets() -> Vec<String> {
    secret_values(std::env::vars_os())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn replaces_in_nested_strings_and_ignores_short_secrets() {
        let r = Redactor::new(["supersecret-1".to_string(), "short".to_string()]);
        let mut v =
            json!({"a": "x supersecret-1 y supersecret-1", "b": ["short", {"c": "supersecret-1"}], "n": 3});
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
    fn longer_secret_wins_over_contained_one() {
        let r = Redactor::new(["abcdefgh".to_string(), "abcdefgh-and-more".to_string()]);
        assert_eq!(r.redact_str("abcdefgh-and-more"), "[redacted]");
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
        Redactor::new(["SECRET-VALUE".to_string()])
    }

    #[test]
    fn redact_part_hides_secret_fragments_at_both_edges() {
        let window = b"xxSECRET-VALUEyy";
        // Part starts inside the secret: the fragment is replaced.
        assert_eq!(r().redact_part(window, 8..16).unwrap(), b"[redacted]yy");
        // Part ends inside the secret.
        assert_eq!(r().redact_part(window, 0..6).unwrap(), b"xx[redacted]");
        // Part around the whole secret: one marker.
        assert_eq!(r().redact_part(window, 0..16).unwrap(), b"xx[redacted]yy");
        // No overlap with the part.
        assert_eq!(r().redact_part(window, 14..16), None);
        assert_eq!(r().max_secret_len(), 12);
    }

    #[test]
    fn overlapping_occurrences_merge_into_one_marker() {
        let r = Redactor::new(["abcabcab".to_string()]);
        assert_eq!(r.redact_part(b"abcabcabcab", 0..11).unwrap(), b"[redacted]");
    }
}
