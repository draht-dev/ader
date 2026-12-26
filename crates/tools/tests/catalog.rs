//! The task catalog: identifiers, the prefix declarations, and dispatch through the host.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::ProjectAccess;
use ader_tools::{
    CatalogBuilder, CatalogError, NamespaceInfo, Source, ToolCatalog, ToolEntry, ToolHost, ToolProvider,
};
use serde_json::{json, Value};

fn tool(ns: &[&str], name: &str) -> ToolEntry {
    ToolEntry::new(ns, name, Source::Mcp)
        .description(&format!("Does {name}."))
        .input_schema(json!({"type": "object", "properties": {"q": {"type": "string", "description": "Query"}}, "required": ["q"]}))
}

fn build(tools: Vec<ToolEntry>) -> ToolCatalog {
    let mut builder = CatalogBuilder::with_builtins();
    for t in tools {
        builder.add_tool(t);
    }
    builder.build().unwrap()
}

#[test]
fn names_that_normalize_alike_get_distinct_identifiers_whatever_the_registration_order() {
    let names = ["my-tool", "my_tool", "my tool", "9lives", "_lives", ""];
    let ids = |order: Vec<&str>| -> Vec<(String, String)> {
        let mut builder = CatalogBuilder::new();
        for n in &order {
            // An empty name is refused below; here it is `_`.
            builder.add_tool(ToolEntry::new(&["srv"], if n.is_empty() { "-" } else { n }, Source::Mcp));
        }
        let catalog = builder.build().unwrap();
        let mut ids: Vec<_> = catalog.entries().iter().map(|e| (e.name.clone(), e.id().to_owned())).collect();
        ids.sort();
        ids
    };
    let forward = ids(names.to_vec());
    let mut reversed = names.to_vec();
    reversed.reverse();
    assert_eq!(forward, ids(reversed));
    // Names that already are identifiers keep theirs; the others are normalized and numbered in
    // the order of the original names.
    let id = |name: &str| forward.iter().find(|(n, _)| n == name).unwrap().1.clone();
    assert_eq!(id("my_tool"), "srv.my_tool");
    assert_eq!(id("my tool"), "srv.my_tool_2");
    assert_eq!(id("my-tool"), "srv.my_tool_3");
    assert_eq!(id("_lives"), "srv._lives");
    assert_eq!(id("9lives"), "srv._lives_2");
    let unique: std::collections::BTreeSet<_> = forward.iter().map(|(_, id)| id).collect();
    assert_eq!(unique.len(), forward.len());
}

#[test]
fn a_tool_and_a_namespace_of_one_name_do_not_shadow_each_other() {
    let catalog = build(vec![tool(&[], "fs"), tool(&["fs"], "extra")]);
    // `fs` the namespace keeps its identifier; the tool is `fs_2`.
    assert!(catalog.get("fs.extra").is_some());
    assert!(catalog.get("fs_2").is_some());
    assert!(catalog.get("fs").is_none());
}

#[test]
fn server_names_are_normalized_per_segment() {
    let catalog = build(vec![tool(&["mcp", "dev-radius"], "search")]);
    let entry = catalog.get("mcp.dev_radius.search").unwrap();
    assert_eq!(entry.namespace, ["mcp", "dev-radius"]);
    assert_eq!(entry.namespace_id(), "mcp.dev_radius");
    assert_eq!(entry.member(), "search");
    assert!(catalog.declarations(100_000).contains("dev_radius: {"));
}

#[test]
fn duplicates_and_empty_names_are_refused() {
    let mut builder = CatalogBuilder::new();
    builder.add_tool(tool(&["a"], "x")).add_tool(tool(&["a"], "x"));
    assert_eq!(builder.build().unwrap_err(), CatalogError::Duplicate("a.x".into()));
    let mut builder = CatalogBuilder::new();
    builder.add_tool(tool(&["a"], ""));
    assert_eq!(builder.build().unwrap_err(), CatalogError::EmptyName);
    let mut builder = CatalogBuilder::new();
    builder.add_namespace(NamespaceInfo::new(&["a", ""]));
    assert_eq!(builder.build().unwrap_err(), CatalogError::EmptyName);
}

#[test]
fn entries_are_sorted_and_builtins_stay_unchanged_by_extra_tools() {
    let plain = ToolCatalog::builtin();
    let extended = build(vec![tool(&["mcp", "z"], "b"), tool(&["mcp", "a"], "b")]);
    let ids: Vec<_> = extended.entries().iter().map(|e| e.id().to_owned()).collect();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted);
    for entry in plain.entries() {
        assert_eq!(extended.get(entry.id()), Some(entry));
    }
}

#[test]
fn nested_namespaces_render_as_nested_members_with_a_bounded_index() {
    let mut tools: Vec<_> = (0..30).map(|i| tool(&["mcp", "big"], &format!("t{i:02}"))).collect();
    tools.push(tool(&["mcp", "small"], "one"));
    let catalog = build(tools);
    let none = catalog.declarations(0);
    assert!(!none.contains("declare const tools"));
    assert!(
        none.ends_with(
            "// More tools (use api for signatures): exec, fs.list, fs.read, fs.remove, fs.rename, fs.write, \
             mcp.big.* (30 tools), mcp.small.one"
        ),
        "{none}"
    );
    let some = catalog.declarations(100_000);
    assert!(some.contains("  mcp: {\n    big: {\n      /** Does t00. */\n      t00("), "{some}");
    assert!(some.contains("    small: {\n      /** Does one. */\n      one("));
    assert!(!some.contains("More tools"));
}

/// `value` as JSON text with every object's keys in reverse order. Parsing it back gives the
/// schema as a server that writes its keys in another order would send it. serde_json keeps
/// parsed keys sorted unless its `preserve_order` feature is on somewhere in the build; the
/// renderers sort explicitly, so the result is the same either way.
fn written_backwards(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let members: Vec<_> = map
                .iter()
                .rev()
                .map(|(k, v)| format!("{}:{}", Value::from(k.as_str()), written_backwards(v)))
                .collect();
            format!("{{{}}}", members.join(","))
        }
        Value::Array(items) => {
            format!("[{}]", items.iter().map(written_backwards).collect::<Vec<_>>().join(","))
        }
        other => other.to_string(),
    }
}

fn reparsed(value: &Value) -> Value {
    serde_json::from_str(&written_backwards(value)).unwrap()
}

fn schema(i: usize) -> Value {
    json!({
        "type": "object",
        "properties": {
            "zeta": {"type": "integer", "minimum": 1, "maximum": 9, "description": "Last"},
            "alpha": {"$ref": "#/$defs/Item"},
            "mode": {"enum": ["a", "b", i.to_string()]},
            "when": {"anyOf": [{"type": "string", "format": "date"}, {"type": "null"}]}
        },
        "required": ["alpha", "mode"],
        "additionalProperties": false,
        "$defs": {"Item": {"type": "object", "properties": {"id": {"type": "string"}, "n": {"type": "number"}}, "required": ["id"]}}
    })
}

fn extra(reverse_order: bool, permute_keys: bool) -> ToolCatalog {
    let mut tools: Vec<_> = (0..12)
        .map(|i| {
            let ns: &[&str] = match i % 3 {
                0 => &["mcp", "github"],
                1 => &["mcp", "dev-radius"],
                _ => &["code"],
            };
            let source = if ns[0] == "code" { Source::Code } else { Source::Mcp };
            let mut input = schema(i);
            if permute_keys {
                input = reparsed(&input);
            }
            let mut entry = ToolEntry::new(ns, &format!("tool-{i}"), source)
                .description(&format!("Does thing {i}.\nSecond line."))
                .input_schema(input.clone())
                .output_schema(input);
            entry.overloads = Vec::new();
            entry
        })
        .collect();
    if reverse_order {
        tools.reverse();
    }
    let mut builder = CatalogBuilder::with_builtins();
    let infos = [NamespaceInfo::new(&["mcp", "github"]).description("GitHub"), NamespaceInfo::new(&["code"])];
    for info in if reverse_order { infos.into_iter().rev().collect::<Vec<_>>() } else { infos.to_vec() } {
        builder.add_namespace(info);
    }
    for t in tools {
        builder.add_tool(t);
    }
    builder.build().unwrap()
}

#[test]
fn what_is_declared_of_the_built_in_tools_does_not_depend_on_other_sources() {
    let declared = |catalog: &ToolCatalog, budget: usize| -> Vec<String> {
        let text = catalog.declarations(budget);
        let shown = |entry: &&ToolEntry| match entry.namespace_id() {
            "" => text.contains(&format!("\n  {}(args", entry.member())),
            _ => text.contains(&format!("\n    {}(args", entry.member())),
        };
        catalog
            .entries()
            .iter()
            .filter(|e| e.source == Source::Builtin)
            .filter(shown)
            .map(|e| e.id().to_owned())
            .collect()
    };
    // Shorter and longer than the built-in ones, in a namespace before `fs` and in one after it.
    let long = "Long ".repeat(150);
    let others = build(vec![
        tool(&["code"], "short"),
        tool(&["code"], "long").description(&long),
        tool(&["mcp", "docs"], "search"),
        tool(&["mcp", "docs"], "lookup").description(&long),
    ]);
    let alone = build(Vec::new());
    for budget in (0..=2_500).step_by(20) {
        assert_eq!(declared(&others, budget), declared(&alone, budget), "budget {budget}");
    }
    assert_eq!(declared(&others, 2_500).len(), 6);
}

#[test]
fn declarations_do_not_depend_on_registration_order_or_schema_key_order() {
    let reference = extra(false, false);
    // The permuted schemas are written in another key order.
    let schema = reference.get("code.tool_2").unwrap().input_schema.clone();
    assert_ne!(written_backwards(&schema), schema.to_string());
    // An expected order that does not come from the renderer under test: namespaces by name, tools by
    // identifier within them (`tool_11` before `tool_2`), the root's own tools first.
    let full = reference.declarations(100_000);
    let members: Vec<&str> = full
        .lines()
        .filter_map(|l| l.trim_start().split_once("(args").map(|(name, _)| name))
        .filter(|n| !n.starts_with('/') && !n.starts_with('*'))
        .collect();
    let expected = [
        "exec", "tool_11", "tool_2", "tool_5", "tool_8", "list", "read", "read", "remove", "rename", "write",
        "tool_1", "tool_10", "tool_4", "tool_7", "tool_0", "tool_3", "tool_6", "tool_9",
    ];
    assert_eq!(members, expected);
    for budget in [0, 50, 300, 1200, 100_000] {
        let expected = reference.declarations(budget);
        for (reverse, keys) in [(true, false), (false, true), (true, true)] {
            assert_eq!(extra(reverse, keys).declarations(budget), expected, "budget {budget}");
        }
    }
    for name in ["tool-0", "code.tool-2", "mcp.dev-radius.tool-1"] {
        let query = [json!(name)];
        assert_eq!(reference.api(&query).unwrap(), extra(true, true).api(&query).unwrap());
    }
    let search = [json!({"query": "second line thing"})];
    assert_eq!(reference.api(&search).unwrap(), extra(true, true).api(&search).unwrap());
}

#[test]
fn a_changed_schema_changes_the_declarations() {
    let tool_with = |max: u32| {
        let mut builder = CatalogBuilder::new();
        builder.add_tool(tool(&["x"], "y").input_schema(
            json!({"type": "object", "properties": {"n": {"type": "integer", "maximum": max}}}),
        ));
        builder.build().unwrap().declarations(100_000)
    };
    assert_eq!(tool_with(5), tool_with(5));
    assert_ne!(tool_with(5), tool_with(6));
}

struct Echo;

impl ToolProvider for Echo {
    fn project_access(&self, _tool: &ToolEntry) -> ProjectAccess {
        ProjectAccess::None
    }

    fn policy(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn truncate(&self, _tool: &ToolEntry) -> &'static [ader_tools::TruncateField<'static>] {
        &[]
    }

    fn call(&self, tool: &ToolEntry, args: &Value, _ctx: &CallContext<'_>) -> Result<Value, HostError> {
        Ok(json!({"tool": tool.id(), "args": args}))
    }
}

fn host_with(catalog: ToolCatalog, provider: Option<Arc<dyn ToolProvider>>) -> (tempfile::TempDir, ToolHost) {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default())
        .unwrap()
        .with_catalog(Arc::new(catalog.sanitized(&Redactor::default()).unwrap()))
        .unwrap();
    if let Some(p) = provider {
        host = host.with_provider(Source::Mcp, p);
    }
    (dir, host)
}

fn call(host: &ToolHost, name: &str, args: Value) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(name, args, &CallContext::new(Instant::now() + Duration::from_secs(5), &cancel))
}

#[test]
fn the_host_lists_and_dispatches_what_the_catalog_has() {
    let (_dir, host) = host_with(build(vec![tool(&["mcp", "dev-radius"], "search")]), Some(Arc::new(Echo)));
    let functions = host.functions();
    assert!(
        functions.contains(&"mcp.dev_radius.search".to_owned()) && functions.contains(&"fs.read".to_owned())
    );
    assert_eq!(
        call(&host, "mcp.dev_radius.search", json!({"q": "x"})).unwrap(),
        json!({"tool": "mcp.dev_radius.search", "args": {"q": "x"}})
    );
    // Built-in tools still run through their own implementation.
    assert!(call(&host, "fs.list", json!({})).is_ok());
    // `api` answers from the same catalog.
    let text = call(&host, "@api", json!({"names": ["dev-radius"]})).unwrap();
    assert!(text.as_str().unwrap().contains("tools.mcp.dev_radius.search("), "{text}");
}

#[test]
fn unknown_tools_and_tools_without_a_provider_fail() {
    let (_dir, host) = host_with(build(vec![tool(&["mcp", "x"], "y")]), None);
    let err = call(&host, "mcp.x.y", json!({})).unwrap_err();
    assert!(err.message.contains("no provider"), "{}", err.message);
    let err = call(&host, "mcp.x.nope", json!({})).unwrap_err();
    assert!(err.message.contains("unknown host function") && err.message.contains("mcp.x.y"));
    // A catalog without the built-ins does not run them either.
    let (_dir, host) = host_with(CatalogBuilder::new().build().unwrap(), None);
    assert!(call(&host, "fs.list", json!({})).is_err());
    assert!(host.functions().is_empty());
}

/// An MCP server of a name that is missing there would share the namespace, and listing its tools would take
/// ader's own functions away.
#[test]
fn every_namespace_ader_has_itself_is_reserved() {
    let config = Config::parse("allow.net = [\"docs.example\"]", Path::new("ader.toml")).unwrap();
    let mut builder = CatalogBuilder::from(&*ToolCatalog::builtin());
    ader_tools::register_code(&mut builder);
    let catalog = Arc::new(builder.build().unwrap()).for_config(&config).unwrap();
    let own: BTreeSet<&str> = catalog.namespaces().iter().map(|n| n.info.path[0].as_str()).collect();
    assert_eq!(own, BTreeSet::from_iter(ader_tools::OWN_NAMESPACES.iter().copied()));
}
