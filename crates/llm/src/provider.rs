//! Provider selection from a `provider/model` string and the environment.
//!
//! Credentials and base URLs come from the environment only, never from `ader.toml`: a
//! project-controlled file must not be able to send a key to a host of its choosing.
//!
//! | provider       | key                                  | base URL (default)                                          |
//! |----------------|--------------------------------------|-------------------------------------------------------------|
//! | `anthropic`    | `ANTHROPIC_API_KEY` / `_AUTH_TOKEN`  | `ANTHROPIC_BASE_URL` (api.anthropic.com)                    |
//! | `openai`       | `OPENAI_API_KEY`                     | `OPENAI_BASE_URL` (https://api.openai.com/v1)               |
//! | `openrouter`   | `OPENROUTER_API_KEY`                 | `OPENROUTER_BASE_URL` (https://openrouter.ai/api/v1)        |
//! | `openai-compat`| `OPENAI_COMPAT_API_KEY` (optional)   | `OPENAI_COMPAT_BASE_URL` (required: llama.cpp, vLLM, Ollama)|
//!
//! `openai-compat` has its own variables so that a local server never receives `OPENAI_API_KEY`.
//! With `OPENAI_BASE_URL` set, `openai` needs no key either, as for a local server behind it.

use crate::anthropic::Anthropic;
use crate::error::LlmError;
use crate::http::checked_base;
use crate::openai::{OpenAi, OpenAiFlavor, OPENAI_BASE_URL, OPENROUTER_BASE_URL};
use crate::Provider;

/// The shortest key ader accepts. It must equal `ader_hooks::MIN_CREDENTIAL_BYTES`, the shortest
/// key the redactor masks (the cli tests run a key of exactly this length through both).
const MIN_KEY_BYTES: usize = 16;

/// The provider for `model_use` (`provider/model`), configured from the process environment.
pub fn from_env(model_use: &str) -> Result<Box<dyn Provider>, LlmError> {
    select(model_use, |k| std::env::var(k).ok())
}

fn select(model_use: &str, get: impl Fn(&str) -> Option<String>) -> Result<Box<dyn Provider>, LlmError> {
    let provider = model_use.split_once('/').map_or("", |(p, _)| p);
    let var = |k: &str| get(k).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    // The key as the environment holds it: the provider also redacts its untrimmed form.
    let raw = |k: &str| get(k).filter(|v| !v.trim().is_empty());
    let short = match provider {
        "anthropic" => &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"][..],
        "openai" => &["OPENAI_API_KEY"][..],
        "openrouter" => &["OPENROUTER_API_KEY"][..],
        "openai-compat" => &["OPENAI_COMPAT_API_KEY"][..],
        _ => &[][..],
    };
    for name in short {
        if get(name).is_some_and(|v| !v.trim().is_empty() && v.trim().len() < MIN_KEY_BYTES) {
            return Err(LlmError::Setup(format!(
                "{name} must be at least {MIN_KEY_BYTES} bytes: ader masks the key in everything it writes, and a shorter value would mask ordinary text; for a keyless local server leave {name} unset"
            )));
        }
    }
    let need = |k: &str| var(k).ok_or_else(|| LlmError::Setup(format!("no credentials: set {k}")));
    Ok(match provider {
        "anthropic" => {
            if let Some(base) = var("ANTHROPIC_BASE_URL") {
                checked_base("ANTHROPIC_BASE_URL", &base)?;
            }
            Box::new(Anthropic::from_lookup(&get)?)
        }
        "openai" => {
            let base = var("OPENAI_BASE_URL");
            let key = match (&base, raw("OPENAI_API_KEY")) {
                (_, Some(key)) => Some(key),
                (Some(_), None) => None,
                (None, None) => return Err(LlmError::Setup("no credentials: set OPENAI_API_KEY".into())),
            };
            let base = base.unwrap_or_else(|| OPENAI_BASE_URL.to_owned());
            Box::new(OpenAi::new(OpenAiFlavor::OpenAi, checked_base("OPENAI_BASE_URL", &base)?, key))
        }
        "openrouter" => {
            need("OPENROUTER_API_KEY")?;
            let base = var("OPENROUTER_BASE_URL").unwrap_or_else(|| OPENROUTER_BASE_URL.to_owned());
            Box::new(OpenAi::new(
                OpenAiFlavor::OpenRouter,
                checked_base("OPENROUTER_BASE_URL", &base)?,
                raw("OPENROUTER_API_KEY"),
            ))
        }
        "openai-compat" => {
            let base = need("OPENAI_COMPAT_BASE_URL").map_err(|_| {
                LlmError::Setup("no base URL: set OPENAI_COMPAT_BASE_URL (e.g. http://127.0.0.1:8080/v1)".into())
            })?;
            Box::new(OpenAi::new(
                OpenAiFlavor::Compatible,
                checked_base("OPENAI_COMPAT_BASE_URL", &base)?,
                raw("OPENAI_COMPAT_API_KEY"),
            ))
        }
        other => {
            return Err(LlmError::Setup(format!(
                "unknown provider `{other}` in `{model_use}`; available: anthropic, openai, openrouter, openai-compat"
            )))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
    }

    fn err(model: &str, pairs: &[(&str, &str)]) -> String {
        select(model, env(pairs)).err().expect("expected an error").to_string()
    }

    #[test]
    fn each_provider_needs_its_own_variables() {
        assert!(
            err("openai/gpt-4o", &[("OPENROUTER_API_KEY", "key-1234-abcdefgh")]).contains("OPENAI_API_KEY")
        );
        assert!(
            err("openrouter/a/b", &[("OPENAI_API_KEY", "key-1234-abcdefgh")]).contains("OPENROUTER_API_KEY")
        );
        assert!(err("openai-compat/m", &[("OPENAI_API_KEY", "key-1234-abcdefgh")])
            .contains("OPENAI_COMPAT_BASE_URL"));
        assert!(err("anthropic/m", &[("OPENAI_API_KEY", "key-1234-abcdefgh")]).contains("ANTHROPIC_API_KEY"));
        assert!(err("bogus/m", &[]).contains("unknown provider `bogus`"));
    }

    #[test]
    fn a_key_the_redactor_could_not_mask_is_refused_for_the_active_provider_only() {
        for (model, var) in [
            ("anthropic/m", "ANTHROPIC_API_KEY"),
            ("anthropic/m", "ANTHROPIC_AUTH_TOKEN"),
            ("openai/m", "OPENAI_API_KEY"),
            ("openrouter/a/b", "OPENROUTER_API_KEY"),
            ("openai-compat/m", "OPENAI_COMPAT_API_KEY"),
        ] {
            let base = ("OPENAI_COMPAT_BASE_URL", "http://127.0.0.1:1/v1");
            let mut pairs = vec![
                ("ANTHROPIC_API_KEY", "key-1234-abcdefgh"),
                ("OPENROUTER_API_KEY", "key-1234-abcdefgh"),
                base,
            ];
            pairs.retain(|(n, _)| *n != var);
            // 15 bytes after trimming; "type" is the name of a field of every session record.
            for short in [" abcdefghijklmno\n", "type"] {
                pairs.push((var, short));
                let e = err(model, &pairs);
                assert!(e.contains(var) && e.contains("at least 16 bytes"), "{model} {var}: {e}");
                assert!(e.contains(&format!("leave {var} unset")), "{e}");
                assert!(!e.contains("abcdefghijklmno") && !e.contains("type"), "{e}");
                pairs.pop();
            }
        }
        // Another provider's short key is not this run's concern; 16 bytes are enough.
        let ok = [("OPENAI_API_KEY", "ab"), ("ANTHROPIC_API_KEY", "abcdefghijklmnop")];
        assert!(select("anthropic/m", env(&ok)).is_ok());
        // No key at all stays possible where the provider allows it (a local server).
        for blank in ["", "  \n"] {
            let local =
                [("OPENAI_COMPAT_API_KEY", blank), ("OPENAI_COMPAT_BASE_URL", "http://127.0.0.1:1/v1")];
            assert!(select("openai-compat/m", env(&local)).is_ok(), "{blank:?}");
        }
    }

    #[test]
    fn selects_each_provider() {
        for (model, pairs) in [
            ("anthropic/claude-haiku-5-5", &[("ANTHROPIC_API_KEY", "key-1234-abcdefgh")][..]),
            ("openai/gpt-4o", &[("OPENAI_API_KEY", "key-1234-abcdefgh")][..]),
            ("openai/local", &[("OPENAI_BASE_URL", "http://127.0.0.1:8080/v1")][..]),
            ("openrouter/vendor/model", &[("OPENROUTER_API_KEY", "key-1234-abcdefgh")][..]),
            ("openai-compat/m", &[("OPENAI_COMPAT_BASE_URL", "http://127.0.0.1:1/v1")][..]),
        ] {
            assert!(select(model, env(pairs)).is_ok(), "{model}");
        }
    }

    #[test]
    fn a_base_url_with_userinfo_query_or_fragment_is_refused_without_quoting_it() {
        for bad in [
            "https://user:s3cret@host/v1",
            "https://host/v1?key=s3cret",
            "https://host/v1#s3cret",
            "http://a@b",
        ] {
            for (model, var) in [("openai/m", "OPENAI_BASE_URL"), ("anthropic/m", "ANTHROPIC_BASE_URL")] {
                let e = err(
                    model,
                    &[
                        ("OPENAI_API_KEY", "key-1234-abcdefgh"),
                        ("ANTHROPIC_API_KEY", "key-1234-abcdefgh"),
                        (var, bad),
                    ],
                );
                assert!(e.contains("must not contain credentials"), "{bad}: {e}");
                assert!(!e.contains("s3cret"), "{e}");
            }
        }
    }

    #[test]
    fn a_base_url_must_be_http_or_https() {
        for bad in ["ftp://x/v1", "127.0.0.1:8080", "http://", "http://a b/v1", "file:///etc"] {
            let e = err("openai/m", &[("OPENAI_API_KEY", "key-1234-abcdefgh"), ("OPENAI_BASE_URL", bad)]);
            assert!(e.contains("OPENAI_BASE_URL must be"), "{bad}: {e}");
        }
    }
}
