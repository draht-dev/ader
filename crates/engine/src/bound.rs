//! Bounds the text of an error, so what a script throws cannot outgrow the output cap.

use serde_json::{Map, Value};

/// Longest error name kept.
pub(crate) const NAME_BYTES: usize = 200;
/// Allowance for error text even when the script's own output already used the whole cap.
pub(crate) const ERROR_FLOOR: usize = 1024;
/// Key under which cut fields are kept, as a JSON prefix.
const CUT_FIELDS_KEY: &str = "truncated_fields";

pub(crate) struct Bounded {
    pub name: String,
    pub message: String,
    pub fields: Map<String, Value>,
    /// Bytes of name, message and fields left out.
    pub omitted: u64,
}

fn marker(omitted: usize) -> String {
    format!("... [{omitted} bytes omitted]")
}

/// Cuts `text` to `max` bytes on a char boundary, adding a marker that says what was left out.
fn cut(text: &str, max: usize) -> (String, usize) {
    if text.len() <= max {
        return (text.to_owned(), 0);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = text.len() - end;
    (format!("{}{}", &text[..end], marker(omitted)), omitted)
}

/// Like [`cut`], for text that is embedded in a JSON string: `max` counts escaped bytes.
fn cut_escaped(text: &str, max: usize) -> (String, usize) {
    let mut used = 0;
    for (index, c) in text.char_indices() {
        let size = match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if c < ' ' => 6,
            c => c.len_utf8(),
        };
        if used + size > max {
            let omitted = text.len() - index;
            return (format!("{}{}", &text[..index], marker(omitted)), omitted);
        }
        used += size;
    }
    (text.to_owned(), 0)
}

/// Keeps name, message and serialized fields within `allowance` bytes plus three short markers.
/// Fields that do not fit become `{"truncated_fields": "<JSON prefix>"}`.
pub(crate) fn bound(name: &str, message: &str, fields: &Map<String, Value>, allowance: usize) -> Bounded {
    let (name, name_cut) = cut(name, NAME_BYTES.min(allowance));
    let json = if fields.is_empty() { String::new() } else { Value::Object(fields.clone()).to_string() };
    let fields_budget = json.len().min(allowance / 4);
    let message_budget = allowance.saturating_sub(name.len()).saturating_sub(fields_budget);
    let (message, message_cut) = cut(message, message_budget);
    let (fields, fields_cut) = if json.len() <= fields_budget {
        (fields.clone(), 0)
    } else {
        let (prefix, omitted) = cut_escaped(&json, fields_budget);
        let mut cut_fields = Map::new();
        cut_fields.insert(CUT_FIELDS_KEY.into(), Value::String(prefix));
        (cut_fields, omitted)
    };
    Bounded { name, message, fields, omitted: (name_cut + message_cut + fields_cut) as u64 }
}

/// The complete error as it is kept in the spill file.
pub(crate) fn full_text(name: &str, message: &str, fields: &Map<String, Value>) -> String {
    let mut text = format!("{name}: {message}");
    if !fields.is_empty() {
        text.push('\n');
        text.push_str(&Value::Object(fields.clone()).to_string());
    }
    text
}
