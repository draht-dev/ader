//! One catalog for the stable prompt prefix and on-demand discovery. The order of
//! overloads is significant (e.g. whole-file `fs.read` before a range read).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use ader_engine::HostError;
use serde::Deserialize;
use serde_json::Value;

use crate::schema::schema_to_type;

const MAX_TYPE_CHARS: usize = 16_000;
const CHARS_PER_TOKEN: usize = 4;
const MAX_LOOKUPS: usize = 32;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Signature {
    #[serde(default)]
    description: String,
    #[serde(default)]
    input_schema: Value,
    #[serde(default)]
    output_schema: Value,
}

impl Signature {
    fn render(&self, name: &str) -> String {
        let description = self.description.trim().replace("*/", "*\\/");
        let doc = if description.is_empty() { String::new() } else { format!("/** {description} */\n") };
        let input = schema_to_type(&self.input_schema, MAX_TYPE_CHARS);
        let output = schema_to_type(&self.output_schema, MAX_TYPE_CHARS);
        format!("{doc}{name}(args: {input}): Promise<{output}>;")
    }
}

type Schemas = BTreeMap<String, Vec<Signature>>;

struct Entry {
    member: String,
    lookup: String,
}

struct Catalog(BTreeMap<String, Entry>);

static BUILTINS: LazyLock<Catalog> = LazyLock::new(|| {
    let schemas = serde_json::from_str(include_str!("builtins.json")).expect("built-in tool schemas");
    Catalog::new(schemas)
});

fn split(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("", name))
}

impl Catalog {
    fn new(schemas: Schemas) -> Self {
        Self(
            schemas
                .into_iter()
                .map(|(name, overloads)| {
                    let (_, method) = split(&name);
                    let render =
                        |id: &str| overloads.iter().map(|sig| sig.render(id)).collect::<Vec<_>>().join("\n");
                    let entry = Entry { member: render(method), lookup: render(&format!("tools.{name}")) };
                    (name, entry)
                })
                .collect(),
        )
    }

    /// Like draht's codemodeSection: pay for whole declarations, cheapest per namespace
    /// first, rotating among namespaces. The index and runtime globals are always present.
    fn prompt(&self, mut budget: usize) -> String {
        let mut groups: BTreeMap<&str, Vec<(usize, &str)>> = BTreeMap::new();
        for (name, entry) in &self.0 {
            let group = split(name).0;
            let cost = entry.member.encode_utf16().count().div_ceil(CHARS_PER_TOKEN);
            groups.entry(group).or_default().push((cost, name));
        }
        for queue in groups.values_mut() {
            queue.sort_unstable();
        }
        let mut shown = BTreeSet::new();
        for round in 0..groups.values().map(Vec::len).max().unwrap_or(0) {
            for queue in groups.values() {
                if let Some(&(cost, name)) = queue.get(round) {
                    if cost <= budget {
                        budget -= cost;
                        shown.insert(name);
                    }
                }
            }
        }
        let mut lines = vec![include_str!("declarations.d.ts").to_owned()];
        let omitted: Vec<_> =
            self.0.keys().map(String::as_str).filter(|name| !shown.contains(name)).collect();
        if !omitted.is_empty() {
            lines.push(format!("// More tools (use api for signatures): {}", omitted.join(", ")));
        }
        if !shown.is_empty() {
            lines.push("declare const tools: {".into());
            for (group, entries) in groups {
                let mut members = Vec::new();
                for (_, name) in entries {
                    if shown.contains(name) {
                        let indent = if group.is_empty() { "  " } else { "    " };
                        members.extend(self.0[name].member.lines().map(|line| format!("{indent}{line}")));
                    }
                }
                if members.is_empty() {
                    continue;
                }
                if !group.is_empty() {
                    lines.push(format!("  {group}: {{"));
                }
                lines.extend(members);
                if !group.is_empty() {
                    lines.push("  };".into());
                }
            }
            lines.push("};".into());
        }
        lines.join("\n")
    }

    fn lookup(&self, names: &[Value]) -> Result<String, HostError> {
        if names.len() > MAX_LOOKUPS {
            return Err(HostError::new("api() accepts at most 32 names"));
        }
        let mut selected = BTreeSet::new();
        let mut unknown = Vec::new();
        for arg in names {
            let Some(raw) = arg.as_str().filter(|s| !s.trim().is_empty() && s.len() <= 256) else {
                return Err(HostError::new("api() expects tool or namespace names (1–256 bytes)"));
            };
            let wanted = raw.trim().to_ascii_lowercase().replace("__", ".").replace('/', ".");
            let wanted = wanted.strip_prefix("tools.").unwrap_or(&wanted);
            if let Some((name, _)) = self.0.get_key_value(wanted) {
                selected.insert(name);
                continue;
            }
            let mut found = false;
            for name in self.0.keys() {
                let (group, method) = split(name);
                if group == wanted || method == wanted {
                    found = true;
                    selected.insert(name);
                }
            }
            if !found {
                unknown.push(format!("// no namespace or tool named {arg}"));
            }
        }
        let answers = selected.into_iter().map(|name| self.0[name].lookup.as_str());
        Ok(answers.chain(unknown.iter().map(String::as_str)).collect::<Vec<_>>().join("\n"))
    }
}

pub fn declarations(budget: usize) -> String {
    BUILTINS.prompt(budget)
}

pub(crate) fn discover(args: &Value) -> Result<Value, HostError> {
    let names = args["names"].as_array().ok_or_else(|| HostError::new("api() expects names"))?;
    BUILTINS.lookup(names).map(Value::String)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{exec, fs, FUNCTIONS};

    #[test]
    fn builtin_names_and_argument_keys_match_the_host() {
        let schemas: Schemas = serde_json::from_str(include_str!("builtins.json")).unwrap();
        assert_eq!(schemas.keys().map(String::as_str).collect::<BTreeSet<_>>(), BTreeSet::from(FUNCTIONS));
        for spec in [fs::READ, fs::WRITE, fs::LIST, fs::RENAME, fs::REMOVE, exec::EXEC] {
            let keys: BTreeSet<_> = schemas[spec.function]
                .iter()
                .flat_map(|sig| sig.input_schema["properties"].as_object().unwrap().keys())
                .map(String::as_str)
                .collect();
            assert_eq!(keys, spec.known.iter().copied().collect(), "{}", spec.function);
        }
    }

    // Adapted from draht's discovery.test.ts: dotted names are actual nested members in ader.
    #[test]
    fn namespace_aliases_and_multiple_matches() {
        let catalog = Catalog::new(
            serde_json::from_str(
                r#"{
            "books.list":[{}], "notes.list":[{}], "notes.read":[{}]
        }"#,
            )
            .unwrap(),
        );
        for name in ["notes.list", "Notes/list", "notes__list", "tools.notes.list"] {
            assert_eq!(
                catalog.lookup(&[name.into()]).unwrap(),
                "tools.notes.list(args: unknown): Promise<unknown>;"
            );
        }
        let both = catalog.lookup(&["list".into(), "notes.list".into()]).unwrap();
        assert_eq!(both.matches(".list(").count(), 2);
        assert!(!both.contains(".read("));
        assert!(catalog.lookup(&["missing".into()]).unwrap().contains("no namespace or tool"));
        assert!(catalog.lookup(&[true.into()]).is_err());
        assert!(catalog.lookup(&vec!["list".into(); MAX_LOOKUPS + 1]).is_err());
    }

    #[test]
    fn round_robin_budget_is_stable_across_input_order() {
        let first = Catalog::new(
            serde_json::from_str(
                r#"{
            "a.long":[{"description":"longer"}], "a.x":[{}], "b.y":[{}], "a.z":[{}]
        }"#,
            )
            .unwrap(),
        );
        let second = Catalog::new(
            serde_json::from_str(
                r#"{
            "a.z":[{}], "b.y":[{}], "a.x":[{}], "a.long":[{"description":"longer"}]
        }"#,
            )
            .unwrap(),
        );
        let budget = 2 * "x(args: unknown): Promise<unknown>;".len().div_ceil(CHARS_PER_TOKEN);
        let prompt = first.prompt(budget);
        assert_eq!(prompt, second.prompt(budget));
        assert!(prompt.contains("x(args:") && prompt.contains("y(args:"));
        assert!(!prompt.contains("z(args:") && !prompt.contains("long(args:"));
        assert!(prompt.contains("a.long, a.z"));
        assert!(first.prompt(0).contains("a.long, a.x, a.z, b.y"));
    }
}
