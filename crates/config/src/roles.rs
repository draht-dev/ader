//! Roles: a name such as `implement` in `model.use` or `--model` that stands for a chain of models. The chains come
//! from the project's `.draht/router.json`, the file of draht's `@draht/router` (see docs/router.md).
//!
//! A project's file is untrusted input. It chooses among models and nothing else: base URLs, headers and keys come
//! from the environment, and a field that tries to set one is ignored and named in a warning.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::{read_file, ConfigError};

/// The router file, relative to the project root.
pub const ROUTER_FILE: &str = ".draht/router.json";
/// The models one role may name, the primary included.
const MAX_CHAIN: usize = 16;
/// Longest role name, provider or model id.
const MAX_NAME_BYTES: usize = 256;
/// Ignored fields and known roles that a message lists by name.
const MAX_LISTED: usize = 10;
/// Characters of a name from the file that a message shows.
const MAX_SHOWN: usize = 64;

/// What `model.use` or `--model` names. A slash decides: a value with one is a model, one without is a role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelChoice<'a> {
    /// `provider/model-id`.
    Model(&'a str),
    Role(&'a str),
}

impl<'a> ModelChoice<'a> {
    /// `None` when `value` is neither: a missing provider or model id, or no possible role name (ASCII letters,
    /// digits, `.`, `_` and `-`, starting with a letter or digit).
    pub fn parse(value: &'a str) -> Option<Self> {
        match value.split_once('/') {
            Some((provider, model)) => {
                (!provider.is_empty() && !model.is_empty()).then_some(Self::Model(value))
            }
            None => {
                let named = value.len() <= MAX_NAME_BYTES
                    && value.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && value.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
                named.then_some(Self::Role(value))
            }
        }
    }
}

/// The models of one role, in the order they are tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChain {
    pub role: String,
    /// `provider/model-id`, the primary first; at least one, each once.
    pub models: Vec<String>,
    /// What of the file was ignored, for the user to see.
    pub warnings: Vec<String>,
}

/// Reads the chain of `role` from `<project_root>/.draht/router.json`; `None` when there is no such file. Only the entry
/// of `role` has to be valid. An unreadable file, an unknown role and an empty or malformed chain are errors that name
/// the file and the field.
pub fn load_role(project_root: &Path, role: &str) -> Result<Option<RoleChain>, ConfigError> {
    router_text(project_root)?.map(|text| parse_role(&text, role)).transpose()
}

/// Candidate names for the terminal picker. Validate the selected chain with load_role before use.
pub fn role_names(project_root: &Path) -> Result<Vec<String>, ConfigError> {
    let Some(text) = router_text(project_root)? else { return Ok(Vec::new()) };
    let roles = parse_router(&text)?;
    Ok(roles
        .into_iter()
        .filter_map(|(name, entry)| {
            (entry.is_object() && matches!(ModelChoice::parse(&name), Some(ModelChoice::Role(_))))
                .then_some(name)
        })
        .collect())
}

fn router_text(project_root: &Path) -> Result<Option<String>, ConfigError> {
    let label = Path::new(ROUTER_FILE);
    // `.draht` too: a link in a cloned project could lead to a file elsewhere on the machine.
    if fs::symlink_metadata(project_root.join(".draht")).is_ok_and(|m| m.is_symlink()) {
        return Err(error(None, ".draht is a symbolic link; refusing to follow it"));
    }
    read_file(&project_root.join(label), label)
}

fn parse_router(text: &str) -> Result<Map<String, Value>, ConfigError> {
    let value: Value = serde_json::from_str(text).map_err(|e| ConfigError {
        line: Some(e.line()).filter(|line| *line > 0),
        ..error(None, format!("not valid JSON: {e}"))
    })?;
    let Value::Object(roles) = value else {
        return Err(error(None, format!("expected an object of roles, got {}", kind(&value))));
    };
    Ok(roles)
}

fn parse_role(text: &str, role: &str) -> Result<RoleChain, ConfigError> {
    let roles = parse_router(text)?;
    let Some(entry) = roles.get(role) else {
        let known: Vec<&String> = roles.iter().filter(|(_, v)| v.is_object()).map(|(name, _)| name).collect();
        return Err(error(
            Some(role),
            format!(
                "unknown role; roles in this file: {} (a model is written provider/model)",
                listed(&known)
            ),
        ));
    };
    let Value::Object(entry) = entry else {
        return Err(error(Some(role), format!("expected an object with `primary`, got {}", kind(entry))));
    };

    let field = format!("{role}.primary");
    let Some(primary) = entry.get("primary") else {
        return Err(error(Some(&field), "missing: the role names no model"));
    };
    let mut models = vec![model_ref(primary, &field)?];
    let field = format!("{role}.fallbacks");
    let fallbacks = match entry.get("fallbacks") {
        None => &[][..],
        Some(Value::Array(items)) => items,
        Some(other) => return Err(error(Some(&field), format!("expected an array, got {}", kind(other)))),
    };
    if fallbacks.len() >= MAX_CHAIN {
        return Err(error(
            Some(&field),
            format!("at most {} fallbacks are possible, got {}", MAX_CHAIN - 1, fallbacks.len()),
        ));
    }
    for (i, item) in fallbacks.iter().enumerate() {
        let field = format!("{field}[{i}]");
        let model = model_ref(item, &field)?;
        if models.contains(&model) {
            return Err(error(Some(&field), format!("`{model}` is in the chain already")));
        }
        models.push(model);
    }
    Ok(RoleChain { role: role.to_owned(), models, warnings: ignored(&roles).into_iter().collect() })
}

/// `{"provider": "...", "model": "..."}` as `provider/model`.
fn model_ref(value: &Value, field: &str) -> Result<String, ConfigError> {
    let Value::Object(reference) = value else {
        let got = kind(value);
        return Err(error(Some(field), format!("expected {{\"provider\", \"model\"}}, got {got}")));
    };
    // What the file holds in the wrong place can be a credential, so no message quotes a value.
    let part = |name: &str, slash: bool| {
        let field = format!("{field}.{name}");
        match reference.get(name) {
            None => Err(error(Some(&field), "missing")),
            Some(Value::String(s))
                if !s.is_empty()
                    && s.len() <= MAX_NAME_BYTES
                    && !s.contains(|c: char| c.is_whitespace() || c.is_control() || (c == '/' && !slash)) =>
            {
                Ok(s.as_str())
            }
            Some(Value::String(_)) => {
                let rule = if slash { "" } else { ", `/`" };
                Err(error(
                    Some(&field),
                    format!(
                        "expected 1 to {MAX_NAME_BYTES} bytes without blanks{rule} or control characters"
                    ),
                ))
            }
            Some(other) => Err(error(Some(&field), format!("expected a string, got {}", kind(other)))),
        }
    };
    Ok(format!("{}/{}", part("provider", false)?, part("model", true)?))
}

/// A warning that names every field ader does not read, of all roles in the file.
fn ignored(roles: &Map<String, Value>) -> Option<String> {
    let mut fields = Vec::new();
    for (role, entry) in roles {
        let Value::Object(entry) = entry else {
            fields.push(role.clone());
            continue;
        };
        let mut unknown = |at: &str, object: &Map<String, Value>, known: [&str; 2]| {
            let extra = object.keys().filter(|key| !known.contains(&key.as_str()));
            fields.extend(extra.map(|key| format!("{at}.{key}")));
        };
        unknown(role, entry, ["primary", "fallbacks"]);
        if let Some(primary) = entry.get("primary").and_then(Value::as_object) {
            unknown(&format!("{role}.primary"), primary, ["provider", "model"]);
        }
        for (i, item) in entry.get("fallbacks").and_then(Value::as_array).into_iter().flatten().enumerate() {
            if let Some(item) = item.as_object() {
                unknown(&format!("{role}.fallbacks[{i}]"), item, ["provider", "model"]);
            }
        }
    }
    (!fields.is_empty()).then(|| {
        format!(
            "{ROUTER_FILE}: ignored {}: ader takes only `provider` and `model` from this file; base URLs, headers and \
             keys come from the environment",
            listed(&fields)
        )
    })
}

/// Names from the file for a message: bounded in number and length, without control characters.
fn listed<S: AsRef<str>>(names: &[S]) -> String {
    if names.is_empty() {
        return "none".to_owned();
    }
    let shown: Vec<String> = names
        .iter()
        .take(MAX_LISTED)
        .map(|name| {
            let name = name.as_ref();
            let mut out: String =
                name.chars().take(MAX_SHOWN).map(|c| if c.is_control() { '?' } else { c }).collect();
            if name.chars().nth(MAX_SHOWN).is_some() {
                out.push_str("...");
            }
            format!("`{out}`")
        })
        .collect();
    let more = names.len() - shown.len();
    shown.join(", ") + &if more > 0 { format!(" and {more} more") } else { String::new() }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn error(field: Option<&str>, message: impl Into<String>) -> ConfigError {
    ConfigError {
        path: PathBuf::from(ROUTER_FILE),
        line: None,
        field: field.map(str::to_owned),
        message: message.into(),
        global_lookup: false,
        loosens: false,
    }
}
