//! Secret redaction for host-call results.

use std::borrow::Cow;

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

/// Values of the secret-looking variables of this process.
pub fn env_secrets() -> Vec<String> {
    std::env::vars_os()
        .filter(|(name, _)| name.to_str().is_some_and(is_secret_name))
        .filter_map(|(_, value)| value.into_string().ok())
        .collect()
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
