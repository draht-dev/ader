//! JSON Schema to TypeScript for the prompt and `api()`. A display type, not a validator.
//! Follows draht/packages/codemode/src/declarations.ts; never fetch external references.

use std::collections::BTreeSet;

use percent_encoding::percent_decode_str;
use serde_json::Value;

const MAX_REFS: usize = 32;
const MAX_DEPTH: usize = 64;
/// Work units per rendering, shared by every node, literal piece and collection entry; with the
/// output cap this bounds the work for any schema, whatever shape the size is spent on.
const MAX_WORK: usize = 40_000;
/// The stop signal is polled each time this many units were charged.
const CHECK_EVERY: usize = 64;
/// A declared property type longer than this many UTF-16 code units is not repeated in an index signature.
const MAX_INDEX_PART_UNITS: usize = 200;
/// A UTF-16 unit takes at most this many UTF-8 bytes (an astral character is two units and four bytes).
const MAX_BYTES_PER_UNIT: usize = 3;

pub fn schema_to_type(schema: &Value, max_chars: usize) -> String {
    schema_to_type_until(schema, max_chars, &|| false)
}

/// Like [`schema_to_type`], but renders `unknown` once `stop` returns true (polled every few
/// units of work): a caller past its deadline gets no more work out of one huge schema.
/// `max_chars` is in UTF-16 code units, like every length in the prompt budget.
pub(crate) fn schema_to_type_until(schema: &Value, max_chars: usize, stop: &dyn Fn() -> bool) -> String {
    render_counted(schema, max_chars, stop).0
}

/// The type and the work it took, in units of schema nodes, literal pieces and collection entries.
/// For tests of the limits: the work is bounded by one shared budget, not by the size of the
/// schema's literals or collections.
#[doc(hidden)]
pub fn schema_work(schema: &Value, max_chars: usize) -> (String, usize) {
    render_counted(schema, max_chars, &|| false)
}

/// [`schema_work`] that polls `stop` like a deadline would.
#[doc(hidden)]
pub fn schema_work_until(schema: &Value, max_chars: usize, stop: &dyn Fn() -> bool) -> (String, usize) {
    render_counted(schema, max_chars, stop)
}

/// The work done on one schema, for every pass together, and the stop signal.
struct Meter<'s> {
    work: usize,
    since_poll: usize,
    stop: &'s dyn Fn() -> bool,
    /// Set once the budget is spent or the stop signal fired: nothing more is charged or built.
    exhausted: bool,
    stopped: bool,
}

impl Meter<'_> {
    /// Charges `units` of work before it is done; `false` when the budget does not cover it or the
    /// stop signal fired. A collection is charged by its length before anything is collected from it.
    fn charge(&mut self, units: usize) -> bool {
        if self.exhausted {
            return false;
        }
        if self.work.saturating_add(units) > MAX_WORK {
            self.exhausted = true;
            return false;
        }
        self.work += units;
        self.since_poll += units;
        if self.since_poll >= CHECK_EVERY {
            self.since_poll = 0;
            if (self.stop)() {
                self.stopped = true;
                self.exhausted = true;
                return false;
            }
        }
        true
    }
}

fn render_counted(schema: &Value, max_chars: usize, stop: &dyn Fn() -> bool) -> (String, usize) {
    let mut meter = Meter { work: 0, since_poll: 0, stop, exhausted: false, stopped: false };
    for tags in [true, false] {
        let mut renderer =
            Renderer { root: schema, resolving: Vec::new(), refs: 0, tags, meter, max_chars, over: false };
        let text = renderer.render(schema, 0);
        let over = renderer.over;
        meter = renderer.meter;
        if !over && text.encode_utf16().count() <= max_chars {
            return (text, meter.work);
        }
        if meter.exhausted {
            break;
        }
    }
    ("unknown".into(), meter.work)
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

struct Renderer<'a, 's> {
    root: &'a Value,
    resolving: Vec<&'a str>,
    refs: usize,
    tags: bool,
    meter: Meter<'s>,
    max_chars: usize,
    /// Set when the work or output limit is hit: the rest renders as `unknown` and the whole type
    /// is given up, so a huge or branching schema costs a bounded amount, not its full expansion.
    over: bool,
}

impl<'a> Renderer<'a, '_> {
    /// Charges `units`; gives the type up when the budget or the stop signal says so.
    fn charge(&mut self, units: usize) -> bool {
        if self.over || !self.meter.charge(units) {
            self.over = true;
            return false;
        }
        true
    }

    fn render(&mut self, schema: &'a Value, depth: usize) -> String {
        if !self.charge(1) {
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
            return self.literal(value);
        }
        if let Some(values) = schema["enum"].as_array() {
            if !self.charge(values.len()) {
                return "unknown".into();
            }
            let mut types = Vec::new();
            for value in values {
                types.push(self.literal(value));
                if self.over {
                    return "unknown".into();
                }
            }
            return union(types.into_iter());
        }
        if let Some(variants) = schema["anyOf"].as_array().or_else(|| schema["oneOf"].as_array()) {
            if !self.charge(variants.len()) {
                return "unknown".into();
            }
            return union(variants.iter().map(|v| self.render(v, depth + 1)));
        }
        if let Some(parts) = schema["allOf"].as_array() {
            if !self.charge(parts.len()) {
                return "unknown".into();
            }
            let types: Vec<_> = parts
                .iter()
                .map(|v| self.render(v, depth + 1))
                .filter(|t| t != "unknown")
                .map(|t| if t.contains(" | ") { format!("({t})") } else { t })
                .collect();
            return if types.is_empty() { "unknown".into() } else { types.join(" & ") };
        }
        if let Some(types) = schema["type"].as_array() {
            if !self.charge(types.len()) {
                return "unknown".into();
            }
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
                if !self.charge(items.len()) {
                    return "unknown".into();
                }
                let mut parts = Vec::new();
                for item in items {
                    parts.push(self.render(item, depth + 1));
                    if self.over {
                        return "unknown".into();
                    }
                }
                format!("[{}]", parts.join(", "))
            }
            _ => "unknown[]".into(),
        }
    }

    fn object(&mut self, schema: &'a Value, depth: usize) -> String {
        let properties = schema["properties"].as_object();
        let required_list = schema["required"].as_array();
        // Both collections are charged before they are copied or sorted.
        if !self.charge(properties.map_or(0, |p| p.len()) + required_list.map_or(0, Vec::len)) {
            return "unknown".into();
        }
        let required: BTreeSet<_> = required_list.into_iter().flatten().filter_map(Value::as_str).collect();
        let mut fields: Vec<_> = properties.into_iter().flatten().collect();
        fields.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
        let mut members = Vec::new();
        let mut property_types = Vec::new();
        let mut any_optional = false;
        let mut units = 0usize;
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
                let tags = constraints(prop, &mut self.meter);
                if !tags.is_empty() {
                    lines.push(format!("// {tags}"));
                }
            }
            let optional = !required.contains(name.as_str());
            any_optional |= optional;
            let ty = self.render(prop, depth + 1);
            lines.push(format!("{}{}: {ty};", key(name), if optional { "?" } else { "" }));
            let member = lines.join("\n");
            // Past the output limit the type is given up, so no further members are built.
            units += member.encode_utf16().count() + 1;
            if self.over || self.meter.exhausted || units > self.max_chars {
                self.over = true;
                return "unknown".into();
            }
            property_types.push(ty);
            members.push(member);
        }
        match schema.get("additionalProperties") {
            Some(Value::Bool(false)) => {}
            Some(extra) => {
                // Every declared property must fit the index signature (TS2411), so it is the union
                // of the extra type and the declared ones; `undefined` for optional ones.
                let mut types = vec![self.render(extra, depth + 1)];
                if property_types.iter().any(|t| t.encode_utf16().count() > MAX_INDEX_PART_UNITS) {
                    types.push("unknown".into());
                } else {
                    types.extend(property_types);
                    if any_optional {
                        types.push("undefined".into());
                    }
                }
                members.push(format!("[key: string]: {};", union(types.into_iter())));
            }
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

fn constraints(prop: &Value, meter: &mut Meter<'_>) -> String {
    // In nullable fields, constraints on the one non-null branch and the property both apply.
    let mut schemas = vec![prop];
    if let Some(variants) = prop["anyOf"].as_array().or_else(|| prop["oneOf"].as_array()) {
        // Scanning for the non-null branch reads the whole list in the worst case.
        if !meter.charge(variants.len()) {
            return String::new();
        }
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
                // Longer tags are dropped below; do not even copy them.
                if value.as_str().is_some_and(|s| s.len() > MAX_TAG_UNITS * MAX_BYTES_PER_UNIT) {
                    continue;
                }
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
        // A default that cannot fit the tag limit is left out without being written out.
        if let Some(text) = literal(&prop["default"], MAX_TAG_UNITS, meter) {
            tags.push(format!("@default {text}"));
        }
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

/// Longest property tag, in UTF-16 code units; longer tags are left out.
const MAX_TAG_UNITS: usize = 80;

impl Renderer<'_, '_> {
    /// A `const` or `enum` member. One that does not fit the output limit gives up the whole type.
    fn literal(&mut self, value: &Value) -> String {
        match literal(value, self.max_chars, &mut self.meter) {
            Some(text) => text,
            None => {
                self.over = true;
                "unknown".into()
            }
        }
    }
}

/// A JSON value as TypeScript literal text with object keys sorted, so the text does not depend
/// on the order a server wrote them in. `None` as soon as the text would exceed `cap` UTF-16 code
/// units or the meter's budget: the walk is iterative and stops there, so neither a deep nor a huge
/// value costs more than that (a string that cannot fit is not even copied).
fn literal(value: &Value, cap: usize, meter: &mut Meter<'_>) -> Option<String> {
    enum Item<'a> {
        Value(&'a Value),
        Text(&'static str),
        Key(&'a str),
    }
    let mut out = String::new();
    let mut units = 0usize;
    let mut stack = vec![Item::Value(value)];
    while let Some(item) = stack.pop() {
        if !meter.charge(1) {
            return None;
        }
        let mut push = |text: &str| {
            out.push_str(text);
            units += text.encode_utf16().count();
        };
        match item {
            Item::Text(text) => push(text),
            Item::Key(key) => {
                if key.len() > cap.saturating_mul(MAX_BYTES_PER_UNIT) {
                    return None;
                }
                push(&Value::from(key).to_string());
                push(":");
            }
            Item::Value(Value::String(s)) => {
                if s.len() > cap.saturating_mul(MAX_BYTES_PER_UNIT) {
                    return None;
                }
                push(&Value::from(s.as_str()).to_string());
            }
            Item::Value(Value::Array(items)) => {
                if items.len() > cap || !meter.charge(items.len()) {
                    return None;
                }
                push("[");
                let mut parts = Vec::with_capacity(items.len() * 2 + 1);
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        parts.push(Item::Text(","));
                    }
                    parts.push(Item::Value(item));
                }
                parts.push(Item::Text("]"));
                stack.extend(parts.into_iter().rev());
            }
            Item::Value(Value::Object(map)) => {
                if map.len() > cap || !meter.charge(map.len()) {
                    return None;
                }
                let mut members: Vec<_> = map.iter().collect();
                members.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
                push("{");
                let mut parts = Vec::with_capacity(members.len() * 3 + 1);
                for (i, (key, member)) in members.into_iter().enumerate() {
                    if i > 0 {
                        parts.push(Item::Text(","));
                    }
                    parts.push(Item::Key(key));
                    parts.push(Item::Value(member));
                }
                parts.push(Item::Text("}"));
                stack.extend(parts.into_iter().rev());
            }
            Item::Value(other) => push(&other.to_string()),
        }
        if units > cap {
            return None;
        }
    }
    Some(out)
}
