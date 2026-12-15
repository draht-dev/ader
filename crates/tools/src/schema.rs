//! JSON Schema to TypeScript for the prompt and `api()`. A display type, not a validator.
//! Follows draht/packages/codemode/src/declarations.ts; never fetch external references.

use std::collections::BTreeSet;

use percent_encoding::percent_decode_str;
use serde_json::Value;

const MAX_REFS: usize = 32;
const MAX_DEPTH: usize = 64;
/// Schema nodes visited per rendering; with the output cap this bounds the work for any schema.
const MAX_NODES: usize = 20_000;

pub fn schema_to_type(schema: &Value, max_chars: usize) -> String {
    for tags in [true, false] {
        let mut renderer =
            Renderer { root: schema, resolving: Vec::new(), refs: 0, tags, nodes: 0, max_chars, over: false };
        let text = renderer.render(schema, 0);
        if !renderer.over && text.encode_utf16().count() <= max_chars {
            return text;
        }
    }
    "unknown".into()
}

/// The subschema a local `$ref` (`#`, `#/$defs/Item`) names in `root`; `None` for remote
/// references, references that name nothing and targets that are not a schema. Pointer segments
/// are URI-decoded and unescaped (`~1` is `/`, `~0` is `~`).
pub(crate) fn resolve<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    if reference != "#" && !reference.starts_with("#/") {
        return None;
    }
    let mut node = root;
    for part in reference.get(2..).unwrap_or_default().split('/').filter(|p| !p.is_empty()) {
        let key = percent_decode_str(part).decode_utf8().ok()?.replace("~1", "/").replace("~0", "~");
        node = node.as_object()?.get(&key)?;
    }
    (node.is_object() || node.is_boolean()).then_some(node)
}

fn union(types: impl Iterator<Item = String>) -> String {
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();
    for ty in types {
        if ty == "unknown" {
            return ty;
        }
        if seen.insert(ty.clone()) {
            unique.push(ty);
        }
    }
    if unique.is_empty() {
        "never".into()
    } else {
        unique.join(" | ")
    }
}

fn key(name: &str) -> String {
    if !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphabetic() || b == b'_' || b == b'$' || (i > 0 && b.is_ascii_digit()))
    {
        name.to_owned()
    } else {
        Value::from(name).to_string()
    }
}

struct Renderer<'a> {
    root: &'a Value,
    resolving: Vec<&'a str>,
    refs: usize,
    tags: bool,
    nodes: usize,
    max_chars: usize,
    /// Set when the work or output limit is hit: the rest renders as `unknown` and the whole type
    /// is given up, so a huge or branching schema costs a bounded amount, not its full expansion.
    over: bool,
}

impl<'a> Renderer<'a> {
    fn render(&mut self, schema: &'a Value, depth: usize) -> String {
        self.nodes += 1;
        if self.over || self.nodes > MAX_NODES {
            self.over = true;
            return "unknown".into();
        }
        let text = self.render_node(schema, depth);
        if text.len() > self.max_chars && text.encode_utf16().count() > self.max_chars {
            self.over = true;
            return "unknown".into();
        }
        text
    }

    fn render_node(&mut self, schema: &'a Value, depth: usize) -> String {
        if depth >= MAX_DEPTH {
            return "unknown".into();
        }
        if let Some(reference) = schema["$ref"].as_str() {
            if self.refs >= MAX_REFS || self.resolving.contains(&reference) {
                return "unknown".into();
            }
            let Some(target) = resolve(self.root, reference) else { return "unknown".into() };
            self.refs += 1;
            self.resolving.push(reference);
            let ty = self.render(target, depth + 1);
            self.resolving.pop();
            return ty;
        }
        if schema == false {
            return "never".into();
        }
        if let Some(value) = schema.get("const") {
            return literal(value);
        }
        if let Some(values) = schema["enum"].as_array() {
            return union(values.iter().map(literal));
        }
        if let Some(variants) = schema["anyOf"].as_array().or_else(|| schema["oneOf"].as_array()) {
            return union(variants.iter().map(|v| self.render(v, depth + 1)));
        }
        if let Some(parts) = schema["allOf"].as_array() {
            let types: Vec<_> = parts
                .iter()
                .map(|v| self.render(v, depth + 1))
                .filter(|t| t != "unknown")
                .map(|t| if t.contains(" | ") { format!("({t})") } else { t })
                .collect();
            return if types.is_empty() { "unknown".into() } else { types.join(" & ") };
        }
        if let Some(types) = schema["type"].as_array() {
            // A member that is not a type name makes the whole list unusable; rendering the schema
            // once per member would repeat the walk at every level.
            if types.iter().any(|t| !t.is_string()) {
                return "unknown".into();
            }
            // Deduplicate before walking object properties or array items again.
            let mut seen = BTreeSet::new();
            return union(
                types
                    .iter()
                    .filter(|t| seen.insert(t.as_str()))
                    .map(|t| self.typed(schema, t.as_str(), depth)),
            );
        }
        self.typed(schema, schema["type"].as_str(), depth)
    }

    fn typed(&mut self, schema: &'a Value, kind: Option<&str>, depth: usize) -> String {
        match kind {
            Some("integer" | "number") => "number".into(),
            Some(t @ ("boolean" | "string" | "null")) => t.into(),
            Some("object") => self.object(schema, depth),
            Some("array") => self.array(schema, depth),
            None if ["properties", "additionalProperties", "required"]
                .iter()
                .any(|k| schema.get(k).is_some()) =>
            {
                self.object(schema, depth)
            }
            None if schema.get("items").is_some() || schema.get("prefixItems").is_some() => {
                self.array(schema, depth)
            }
            _ => "unknown".into(),
        }
    }

    fn array(&mut self, schema: &'a Value, depth: usize) -> String {
        if let Some(item) = schema.get("items").filter(|v| !v.is_array()) {
            return format!("Array<{}>", self.render(item, depth + 1));
        }
        match schema["prefixItems"].as_array().or_else(|| schema["items"].as_array()) {
            Some(items) if !items.is_empty() => {
                let parts: Vec<_> = items.iter().map(|v| self.render(v, depth + 1)).collect();
                format!("[{}]", parts.join(", "))
            }
            _ => "unknown[]".into(),
        }
    }

    fn object(&mut self, schema: &'a Value, depth: usize) -> String {
        let required: BTreeSet<_> =
            schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let mut fields: Vec<_> = schema["properties"].as_object().into_iter().flatten().collect();
        fields.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
        let mut members = Vec::new();
        for (name, prop) in fields {
            let mut lines: Vec<_> = prop["description"]
                .as_str()
                .unwrap_or_default()
                .split(['\n', '\r', '\u{2028}', '\u{2029}'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| format!("// {s}"))
                .collect();
            if self.tags {
                let tags = constraints(prop);
                if !tags.is_empty() {
                    lines.push(format!("// {tags}"));
                }
            }
            let opt = if required.contains(name.as_str()) { "" } else { "?" };
            lines.push(format!("{}{opt}: {};", key(name), self.render(prop, depth + 1)));
            members.push(lines.join("\n"));
        }
        match schema.get("additionalProperties") {
            Some(Value::Bool(false)) => {}
            Some(extra) => members.push(format!("[key: string]: {};", self.render(extra, depth + 1))),
            None if members.is_empty() => members.push("[key: string]: unknown;".into()),
            None => {}
        }
        if members.is_empty() {
            "{}".into()
        } else if members.iter().any(|m| m.starts_with("//")) {
            format!("{{\n  {}\n}}", members.join("\n").replace('\n', "\n  "))
        } else {
            format!("{{ {} }}", members.join(" "))
        }
    }
}

fn constraints(prop: &Value) -> String {
    // In nullable fields, constraints on the one non-null branch and the property both apply.
    let mut schemas = vec![prop];
    if let Some(variants) = prop["anyOf"].as_array().or_else(|| prop["oneOf"].as_array()) {
        let mut non_null = variants.iter().filter(|v| v["type"] != "null");
        if let (Some(branch), None) = (non_null.next(), non_null.next()) {
            schemas.push(branch);
        }
    }
    let mut tags = Vec::new();
    if schemas.iter().any(|s| {
        s["type"] == "integer" || s["type"].as_array().is_some_and(|a| a.iter().any(|v| v == "integer"))
    }) {
        tags.push("@integer".to_owned());
    }
    for name in [
        "minimum",
        "exclusiveMinimum",
        "maximum",
        "exclusiveMaximum",
        "multipleOf",
        "minLength",
        "maxLength",
        "pattern",
        "format",
        "minItems",
        "maxItems",
    ] {
        let values = schemas.iter().filter_map(|s| match name {
            "minimum" if s["exclusiveMinimum"] == true => None,
            "maximum" if s["exclusiveMaximum"] == true => None,
            "exclusiveMinimum" if s[name] == true => s.get("minimum"),
            "exclusiveMaximum" if s[name] == true => s.get("maximum"),
            _ => s.get(name),
        });
        let lower = matches!(name, "minimum" | "exclusiveMinimum" | "minLength" | "minItems");
        if lower || matches!(name, "maximum" | "exclusiveMaximum" | "maxLength" | "maxItems") {
            let numbers = values.filter_map(|v| v.as_f64().map(|n| (n, v)));
            let tightest = numbers.reduce(|a, b| if (b.0 > a.0) == lower { b } else { a });
            if let Some((_, value)) = tightest {
                tags.push(format!("@{name} {value}"));
            }
        } else {
            for value in values.filter(|v| v.is_number() || v.is_string()) {
                let tag =
                    format!("@{name} {}", value.as_str().map_or_else(|| value.to_string(), str::to_owned));
                if tags.last() != Some(&tag) {
                    tags.push(tag);
                }
            }
        }
    }
    if schemas.iter().any(|s| s["uniqueItems"] == true) {
        tags.push("@uniqueItems".into());
    }
    if !prop["default"].is_null() {
        tags.push(format!("@default {}", literal(&prop["default"])));
    }
    if prop["deprecated"] == true {
        tags.push("@deprecated".into());
    }
    tags.retain(|s| s.encode_utf16().count() <= 80);
    tags.join(" ")
        .replace('\n', "\\u000a")
        .replace('\r', "\\u000d")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// A JSON value as TypeScript literal text with object keys sorted, so the text does not
/// depend on the order a server happened to write them in.
fn literal(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut members: Vec<_> = map.iter().collect();
            members.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            let parts: Vec<_> = members
                .into_iter()
                .map(|(k, v)| format!("{}:{}", Value::from(k.as_str()), literal(v)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => format!("[{}]", items.iter().map(literal).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}
