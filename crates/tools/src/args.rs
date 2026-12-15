//! Argument parsing: every function takes one JSON object, and mistakes name the argument.

use ader_engine::HostError;
use ader_hooks::Redactor;
use serde_json::{Map, Value};

/// Name and expected shape of a function's argument object.
pub struct Spec {
    pub function: &'static str,
    /// Shown in every argument error, e.g. `{ path: string, offset?: number }`.
    pub shape: &'static str,
    pub known: &'static [&'static str],
}

pub struct Args<'a> {
    spec: &'static Spec,
    map: &'a Map<String, Value>,
}

impl<'a> Args<'a> {
    pub fn parse(spec: &'static Spec, value: &'a Value) -> Result<Self, HostError> {
        let Some(map) = value.as_object() else {
            return Err(error(spec, "the argument must be an object".into()));
        };
        if let Some(unknown) = map.keys().find(|k| !spec.known.contains(&k.as_str())) {
            return Err(error(spec, format!("unknown argument `{unknown}`")));
        }
        Ok(Self { spec, map })
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        self.map.get(name).filter(|v| !v.is_null())
    }

    fn wrong_type(&self, name: &str, expected: &str) -> HostError {
        error(self.spec, format!("argument `{name}` must be {expected}"))
    }

    pub fn string(&self, name: &str) -> Result<String, HostError> {
        match self.get(name) {
            None => Err(error(self.spec, format!("missing argument `{name}`"))),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(_) => Err(self.wrong_type(name, "a string")),
        }
    }

    pub fn opt_string(&self, name: &str) -> Result<Option<String>, HostError> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(self.wrong_type(name, "a string")),
        }
    }

    pub fn opt_u64(&self, name: &str) -> Result<Option<u64>, HostError> {
        match self.get(name) {
            None => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| self.wrong_type(name, "a non-negative integer")),
        }
    }

    pub fn opt_bool(&self, name: &str) -> Result<Option<bool>, HostError> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(self.wrong_type(name, "a boolean")),
        }
    }

    pub fn opt_string_list(&self, name: &str) -> Result<Option<Vec<String>>, HostError> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .map(Some)
                .ok_or_else(|| self.wrong_type(name, "an array of strings")),
            Some(_) => Err(self.wrong_type(name, "an array of strings")),
        }
    }

    /// A plain error that carries the function's expected shape.
    pub fn error(&self, message: String) -> HostError {
        error(self.spec, message)
    }
}

fn error(spec: &Spec, message: String) -> HostError {
    HostError::new(format!("{}: {message}. Expected {}", spec.function, spec.shape))
}

/// Compact arguments for the audit log. Runs before validation, so it keeps only the keys
/// the function knows; contents are replaced by their byte count, strings are cut and arrays
/// keep their first items with the real length in `<key>_count`. Nested values are dropped.
pub fn log_args(spec: &Spec, args: &Value, redactor: &Redactor) -> Value {
    const MAX_CHARS: usize = 200;
    const MAX_ITEMS: usize = 8;
    let Some(map) = args.as_object() else { return Value::Null };
    // Redact first: a secret that straddles the cutoff would otherwise be cut into a fragment the
    // redactor no longer recognizes.
    let cut = |s: &str| redactor.redact_str(s).chars().take(MAX_CHARS).collect::<String>();
    let mut out = Map::new();
    for key in spec.known {
        let Some(value) = map.get(*key) else { continue };
        match (*key, value) {
            ("content" | "stdin", Value::String(s)) => {
                out.insert(format!("{key}_bytes"), s.len().into());
            }
            (_, Value::String(s)) => {
                out.insert((*key).to_owned(), cut(s).into());
            }
            (_, Value::Array(items)) => {
                if items.len() > MAX_ITEMS {
                    out.insert(format!("{key}_count"), items.len().into());
                }
                let kept = items
                    .iter()
                    .take(MAX_ITEMS)
                    .map(|v| match v {
                        Value::String(s) => Value::String(cut(s)),
                        Value::Number(_) | Value::Bool(_) => v.clone(),
                        _ => Value::Null,
                    })
                    .collect();
                out.insert((*key).to_owned(), Value::Array(kept));
            }
            (_, Value::Number(_) | Value::Bool(_)) => {
                out.insert((*key).to_owned(), value.clone());
            }
            _ => {}
        }
    }
    Value::Object(out)
}
