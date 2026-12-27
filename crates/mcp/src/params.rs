//! Arguments that a tool wants repeated in HTTP headers (`x-mcp-header` in its input schema), so that
//! proxies can route a call without reading its body.

use std::collections::BTreeSet;

use base64::Engine as _;
use serde_json::Value;

const ANNOTATION: &str = "x-mcp-header";
/// The largest integer JavaScript and every other reader agree on.
const MAX_SAFE: i64 = (1 << 53) - 1;

/// One argument, by its path in the arguments, and the header it is repeated in.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Mirror {
    header: String,
    path: Vec<String>,
}

/// The annotations of an input schema. The error says why the tool must not be offered.
pub(crate) fn mirrors(schema: &Value) -> Result<Vec<Mirror>, String> {
    let mut found = Vec::new();
    scan(schema, Some(&mut Vec::new()), &mut found)?;
    let mut names = BTreeSet::new();
    match found.iter().find(|m| !names.insert(m.header.to_ascii_lowercase())) {
        Some(twice) => Err(format!("two parameters use {ANNOTATION} for `{}`", twice.header)),
        None => Ok(found),
    }
}

/// `path` leads here through `properties` only; `None` where a header cannot be derived from
/// the arguments alone (array items, alternatives, conditions, shared definitions).
fn scan(schema: &Value, path: Option<&mut Vec<String>>, found: &mut Vec<Mirror>) -> Result<(), String> {
    let Some(object) = schema.as_object() else { return Ok(()) };
    let mut path = path;
    if let Some(name) = object.get(ANNOTATION) {
        let path = match &path {
            Some(path) if !path.is_empty() => path.to_vec(),
            _ => return Err(format!("{ANNOTATION} is used outside of `properties`")),
        };
        let name = name.as_str().filter(|n| is_token(n));
        let name = name.ok_or_else(|| format!("{ANNOTATION} of `{}` is no header name", path.join(".")))?;
        if !matches!(object.get("type").and_then(Value::as_str), Some("string" | "integer" | "boolean")) {
            return Err(format!("{ANNOTATION} is used on `{}`, which is no plain value", path.join(".")));
        }
        found.push(Mirror { header: format!("Mcp-Param-{name}"), path });
    }
    for (key, value) in object {
        match key.as_str() {
            "properties" => {
                for (name, property) in value.as_object().into_iter().flatten() {
                    match path.as_deref_mut() {
                        Some(path) => {
                            path.push(name.clone());
                            scan(property, Some(path), found)?;
                            path.pop();
                        }
                        None => scan(property, None, found)?,
                    }
                }
            }
            // Maps whose keys are names.
            "$defs" | "definitions" | "patternProperties" | "dependentSchemas" => {
                for inner in value.as_object().into_iter().flat_map(|m| m.values()) {
                    scan(inner, None, found)?;
                }
            }
            // Values, not schemas.
            "const" | "default" | "enum" | "examples" => {}
            _ => match value {
                Value::Array(items) => items.iter().try_for_each(|inner| scan(inner, None, found))?,
                inner => scan(inner, None, found)?,
            },
        }
    }
    Ok(())
}

/// The headers for `args`. An argument that is absent or null has none.
pub(crate) fn headers(mirrors: &[Mirror], args: &Value) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for mirror in mirrors {
        let value = mirror.path.iter().try_fold(args, |at, key| at.get(key));
        let text = match value {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => text.clone(),
            Some(Value::Bool(flag)) => flag.to_string(),
            Some(value) => match value.as_i64() {
                Some(n) if (-MAX_SAFE..=MAX_SAFE).contains(&n) => n.to_string(),
                _ => {
                    return Err(format!(
                        "`{}` must be a string, a boolean or an integer within ±(2^53-1)",
                        mirror.path.join(".")
                    ))
                }
            },
        };
        out.push((mirror.header.clone(), encode(&text)));
    }
    Ok(out)
}

/// `text` as a header value: as it is when that is safe, otherwise marked and in Base64.
pub(crate) fn encode(text: &str) -> String {
    let plain = text.bytes().all(|b| matches!(b, b' '..=b'~' | b'\t'))
        && !text.starts_with([' ', '\t'])
        && !text.ends_with([' ', '\t'])
        && !(text.starts_with("=?base64?") && text.ends_with("?="));
    if plain {
        text.to_owned()
    } else {
        format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode(text))
    }
}

/// RFC 9110 `token`.
fn is_token(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn values_are_encoded_as_the_specification_shows() {
        for (value, header) in [
            ("us-west1", "us-west1"),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(encode(value), header, "{value:?}");
        }
    }

    #[test]
    fn annotated_arguments_become_headers_and_absent_ones_do_not() {
        let schema = json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "where": {"type": "object", "properties": {
                "shard": {"type": "integer", "x-mcp-header": "Shard"},
                "dry": {"type": "boolean", "x-mcp-header": "Dry"},
            }},
            // A parameter that happens to have the annotation's name.
            "x-mcp-header": {"type": "string"},
        }});
        let found = mirrors(&schema).unwrap();
        let of = |args: Value| {
            let mut got = headers(&found, &args)?;
            got.sort();
            Ok::<_, String>(got)
        };
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            of(json!({"region": "eu", "where": {"shard": -7, "dry": false}, "x-mcp-header": "a"})),
            Ok(vec![
                pair("Mcp-Param-Dry", "false"),
                pair("Mcp-Param-Region", "eu"),
                pair("Mcp-Param-Shard", "-7")
            ])
        );
        assert_eq!(of(json!({"region": null, "where": {}})), Ok(vec![]));
        assert!(of(json!({"where": {"shard": 9_007_199_254_740_992_i64}})).is_err());
        assert!(of(json!({"where": {"shard": 1.5}})).is_err());
    }

    #[test]
    fn annotations_that_break_the_rules_reject_the_tool() {
        let annotated = |name: Value, ty: &str| json!({"type": ty, "x-mcp-header": name});
        let good = annotated(json!("Region"), "string");
        for (what, schema) in [
            ("empty", json!({"properties": {"a": annotated(json!(""), "string")}})),
            ("line end", json!({"properties": {"a": annotated(json!("a\r\nb"), "string")}})),
            ("no text", json!({"properties": {"a": annotated(json!(1), "string")}})),
            ("number", json!({"properties": {"a": annotated(json!("A"), "number")}})),
            ("twice", json!({"properties": {"a": good, "b": annotated(json!("REGION"), "string")}})),
            ("root", good.clone()),
            ("items", json!({"properties": {"a": {"type": "array", "items": good}}})),
            ("oneOf", json!({"properties": {"a": {"oneOf": [good]}}})),
            ("nested in oneOf", json!({"oneOf": [{"properties": {"a": good}}]})),
            ("then", json!({"then": {"properties": {"a": good}}})),
            ("$defs", json!({"$defs": {"x": good}, "properties": {"a": {"$ref": "#/$defs/x"}}})),
        ] {
            assert!(mirrors(&schema).is_err(), "{what}");
        }
        assert_eq!(mirrors(&json!({"properties": {"a": {"default": good}}})), Ok(vec![]));
    }
}
