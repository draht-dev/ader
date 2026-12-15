//! Limits and reserved names: hostile schemas and queries cost a bounded amount, providers run
//! behind the hook pipeline, and no registered name can take over a built-in or `api`.

use std::fs;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::{
    schema_to_type, CatalogBuilder, CatalogError, NamespaceInfo, Source, ToolCatalog, ToolEntry, ToolHost,
    ToolProvider, TruncateField,
};
use serde_json::{json, Map, Value};

fn catalog_of(tools: Vec<ToolEntry>) -> ToolCatalog {
    let mut builder = CatalogBuilder::with_builtins();
    for t in tools {
        builder.add_tool(t);
    }
    builder.build().unwrap()
}

fn tool(ns: &[&str], name: &str) -> ToolEntry {
    ToolEntry::new(ns, name, Source::Mcp)
        .description(&format!("Does {name}."))
        .input_schema(json!({"type": "object", "properties": {"q": {"type": "string"}}}))
}

// 1. Search reads schemas iteratively.

#[test]
fn searching_a_schema_with_a_very_long_reference_chain_does_not_overflow_the_stack() {
    let mut defs = Map::new();
    for i in 0..10_000 {
        defs.insert(format!("d{i}"), json!({"$ref": format!("#/$defs/d{}", i + 1)}));
    }
    defs.insert("d10000".into(), json!({"type": "string", "description": "needle"}));
    let schema = json!({"type": "object", "properties": {"a": {"$ref": "#/$defs/d0"}}, "$defs": defs});
    // A small stack: the recursive walk needed far more than this for 10,000 links.
    let found = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let catalog = catalog_of(vec![tool(&["x"], "chain").input_schema(schema)]);
            catalog.api(&[json!({"query": "needle"})]).unwrap()
        })
        .unwrap()
        .join()
        .expect("the search must not overflow the stack");
    // The chain is longer than the reference limit, so the end of it is not read.
    assert!(found.contains("// nothing matches \"needle\""), "{found}");
}

#[test]
fn reference_chains_within_the_limit_are_still_read() {
    let mut defs = Map::new();
    for i in 0..10 {
        defs.insert(format!("d{i}"), json!({"$ref": format!("#/$defs/d{}", i + 1)}));
    }
    defs.insert("d10".into(), json!({"type": "string", "description": "needle"}));
    let schema = json!({"type": "object", "properties": {"a": {"$ref": "#/$defs/d0"}}, "$defs": defs});
    let catalog = catalog_of(vec![tool(&["x"], "chain").input_schema(schema)]);
    assert!(catalog.api(&[json!({"query": "needle"})]).unwrap().contains("tools.x.chain("));
}

// 3. Rendering limits apply while rendering.

#[test]
fn malformed_type_arrays_do_not_repeat_the_walk_at_every_level() {
    let mut schema = json!({"type": "string"});
    for _ in 0..200 {
        schema = json!({"type": ["object", null], "properties": {"a": schema}});
    }
    let started = Instant::now();
    assert_eq!(schema_to_type(&schema, 16_000), "unknown");
    assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
}

#[test]
fn many_references_to_one_huge_literal_stop_at_the_first() {
    let huge = "x".repeat(256 * 1024);
    let mut properties = Map::new();
    for i in 0..32 {
        properties.insert(format!("p{i}"), json!({"$ref": "#/$defs/big"}));
    }
    let schema = json!({"type": "object", "properties": properties, "$defs": {"big": {"const": huge}}});
    let started = Instant::now();
    assert_eq!(schema_to_type(&schema, 16_000), "unknown");
    assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
}

#[test]
fn a_branching_reference_graph_is_cut_by_the_output_limit_and_still_small() {
    let mut defs = Map::new();
    for i in 0..40 {
        let next = format!("#/$defs/L{}", i + 1);
        defs.insert(format!("L{i}"), json!({"properties": {"a": {"$ref": next}, "b": {"$ref": next}}}));
    }
    defs.insert("L40".into(), json!({"type": "string"}));
    let text = schema_to_type(&json!({"$ref": "#/$defs/L0", "$defs": defs}), 16_000);
    assert!(text.len() <= 16_000);
    assert!(text == "unknown" || text.starts_with("{ a?: { a?: {"), "{text}");
}

#[test]
fn object_valued_literals_are_written_with_sorted_keys() {
    let a = json!({"const": {"b": 1, "a": {"y": 2, "x": 3}}});
    assert_eq!(schema_to_type(&a, 1000), r#"{"a":{"x":3,"y":2},"b":1}"#);
    let property = json!({"properties": {"n": {"type": "object", "default": {"z": 1, "a": 2}}}});
    assert!(schema_to_type(&property, 1000).contains(r#"@default {"a":2,"z":1}"#));
}

// 4. Queries are bounded and discovery stops at the deadline.

#[test]
fn oversized_object_form_arguments_are_refused() {
    let catalog = catalog_of(vec![tool(&["x"], "a")]);
    assert!(catalog.api(&[json!({"query": "a".repeat(2000)})]).is_err());
    assert!(catalog.api(&[json!({"query": "a", "namespace": "n".repeat(2000)})]).is_err());
    let many_terms: Vec<String> = (0..16_000).map(|i| format!("t{i}")).collect();
    assert!(catalog.api(&[json!({"query": many_terms.join(" ")})]).is_err());
}

#[test]
fn a_query_with_many_distinct_terms_costs_no_more_than_the_term_limit() {
    let catalog = catalog_of((0..200).map(|i| tool(&["x"], &format!("t{i}"))).collect());
    let query: Vec<String> = (0..150).map(|i| format!("w{i}")).collect();
    let started = Instant::now();
    catalog.api(&[json!({"query": query.join(" ")})]).unwrap();
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
}

#[test]
fn discovery_gives_up_when_asked_to_stop() {
    let catalog = catalog_of((0..200).map(|i| tool(&["x"], &format!("t{i}"))).collect());
    let err = catalog.api_until(&[json!({"query": "does"})], &|| true).unwrap_err();
    assert!(err.message.contains("stopped"), "{}", err.message);
    assert!(catalog.api_until(&[json!({"query": "does"})], &|| false).is_ok());
}

fn host(
    catalog: ToolCatalog,
    redactor: Redactor,
    provider: Option<Arc<dyn ToolProvider>>,
) -> (tempfile::TempDir, ToolHost) {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), redactor)
        .unwrap()
        .with_catalog(Arc::new(catalog));
    if let Some(p) = provider {
        host = host.with_provider(Source::Mcp, p);
    }
    (dir, host)
}

fn call_until(host: &ToolHost, name: &str, args: Value, deadline: Instant) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(name, args, &CallContext { deadline, cancel: &cancel })
}

fn call(host: &ToolHost, name: &str, args: Value) -> Result<Value, HostError> {
    call_until(host, name, args, Instant::now() + Duration::from_secs(30))
}

#[test]
fn the_host_stops_discovery_at_the_script_deadline() {
    let catalog = catalog_of((0..50).map(|i| tool(&["x"], &format!("t{i}"))).collect());
    let (_dir, host) = host(catalog, Redactor::default(), None);
    let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    let err = call_until(&host, "@api", json!({"names": [{"query": "does"}]}), past).unwrap_err();
    assert!(err.message.contains("stopped"), "{}", err.message);
}

// 5. Reserved and exact names.

struct Echo;

impl ToolProvider for Echo {
    fn call(&self, tool: &ToolEntry, args: &Value, _ctx: &CallContext<'_>) -> Result<Value, HostError> {
        Ok(json!({"tool": tool.id(), "args": args}))
    }
}

#[test]
fn a_tool_named_api_is_a_tool_and_does_not_invoke_discovery() {
    let (_dir, host) = host(catalog_of(vec![tool(&[], "api")]), Redactor::default(), Some(Arc::new(Echo)));
    assert!(host.functions().contains(&"api".to_owned()));
    let result = call(&host, "api", json!({"q": 1})).unwrap();
    assert_eq!(result, json!({"tool": "api", "args": {"q": 1}}));
    // Discovery still answers under its own name.
    assert!(call(&host, "@api", json!({"names": ["api"]})).unwrap().as_str().unwrap().contains("tools.api("));
}

#[test]
fn a_namespace_or_tool_cannot_take_a_builtin_identifier() {
    let catalog = catalog_of(vec![tool(&["exec"], "run"), tool(&[], "fs")]);
    assert_eq!(catalog.get("exec").unwrap().source, Source::Builtin);
    assert!(catalog.get("exec_2.run").is_some());
    assert!(catalog.get("fs_2").is_some());
    let (_dir, host) = host(catalog, Redactor::default(), Some(Arc::new(Echo)));
    // The built-in still runs its own implementation (here it is refused: nothing is allowed).
    let err = call(&host, "exec", json!({"cmd": "true"})).unwrap_err();
    assert_eq!(err.name, "Violation", "{err:?}");
    assert!(call(&host, "fs.list", json!({})).is_ok());
    assert_eq!(call(&host, "exec_2.run", json!({})).unwrap()["tool"], "exec_2.run");
}

#[test]
fn an_identifier_is_looked_up_before_looser_spellings() {
    // A server named `exec` is `exec_2` for scripts; `api("exec")` is still the built-in.
    let text = catalog_of(vec![tool(&["exec"], "run")]).api(&[json!("exec")]).unwrap();
    assert!(text.contains("tools.exec(args:") && !text.contains("exec_2"), "{text}");
    let text = catalog_of(vec![tool(&["exec"], "run")]).api(&[json!("exec_2")]).unwrap();
    assert!(text.contains("tools.exec_2.run("), "{text}");
}

#[test]
fn every_identifier_can_be_looked_up_and_depth_is_bounded() {
    let long = "n".repeat(5000);
    let catalog = catalog_of(vec![tool(&[&long, &long], &long)]);
    let entry = catalog.entries().iter().find(|e| e.source == Source::Mcp).unwrap();
    assert!(entry.id().len() <= 1024, "{}", entry.id());
    let text = catalog.api(&[json!(entry.id())]).unwrap();
    assert!(text.contains(&format!("tools.{}(", entry.id())), "{}", &text[..200]);
    let mut builder = CatalogBuilder::new();
    builder.add_tool(tool(&["a", "b", "c", "d", "e", "f", "g", "h"], "t"));
    assert!(matches!(builder.build(), Err(CatalogError::TooDeep(_))));
}

// 2. Provider calls run behind the pipeline.

const SECRET: &str = "sk-provider-secret-value";

struct Provider;

impl ToolProvider for Provider {
    fn policy(&self, tool: &ToolEntry, args: &Value) -> Result<(), HostError> {
        if args["path"] == "/etc/passwd" {
            let mut err = HostError::new(format!("{} may not read that", tool.id()));
            err.name = "Violation".into();
            err.fields.insert("rule".into(), "mcp.deny".into());
            return Err(err);
        }
        Ok(())
    }

    fn budget(&self, _tool: &ToolEntry, args: &Value) -> Result<(), HostError> {
        if args["big"] == true {
            return Err(HostError::new("over budget"));
        }
        Ok(())
    }

    fn log_args(&self, _tool: &ToolEntry, args: &Value) -> Value {
        json!({"path": args["path"]})
    }

    fn truncate(&self, _tool: &ToolEntry) -> &'static [TruncateField<'static>] {
        &[TruncateField { field: "text", prefix: "" }]
    }

    fn call(&self, _tool: &ToolEntry, args: &Value, _ctx: &CallContext<'_>) -> Result<Value, HostError> {
        match args["mode"].as_str() {
            Some("secret") => Ok(json!({"text": format!("token is {SECRET}"), "nested": [SECRET]})),
            Some("fail") => {
                let mut err = HostError::new(format!("server said {SECRET}"));
                err.fields.insert("detail".into(), format!("{SECRET}!").into());
                Err(err)
            }
            Some("long") => Ok(json!({"text": "y".repeat(400 * 1024)})),
            _ => Ok(json!({"text": "fine"})),
        }
    }
}

fn provider_host() -> (tempfile::TempDir, ToolHost) {
    host(
        catalog_of(vec![tool(&["mcp", "srv"], "read")]),
        Redactor::new([SECRET.to_owned()]),
        Some(Arc::new(Provider)),
    )
}

fn audit(dir: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(dir.join(".ader/audit.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn a_provider_result_is_redacted_before_the_script_sees_it() {
    let (_dir, host) = provider_host();
    let result = call(&host, "mcp.srv.read", json!({"path": "a", "mode": "secret"})).unwrap();
    assert!(!result.to_string().contains(SECRET), "{result}");
    assert!(result.to_string().contains("[redacted]"));
}

#[test]
fn a_provider_error_is_redacted_in_message_and_fields() {
    let (_dir, host) = provider_host();
    let err = call(&host, "mcp.srv.read", json!({"path": "a", "mode": "fail"})).unwrap_err();
    assert!(!err.message.contains(SECRET) && !format!("{:?}", err.fields).contains(SECRET), "{err:?}");
}

#[test]
fn a_provider_refusal_is_a_violation_and_the_call_does_not_run() {
    let (dir, host) = provider_host();
    let err = call(&host, "mcp.srv.read", json!({"path": "/etc/passwd", "mode": "secret"})).unwrap_err();
    assert_eq!(err.name, "Violation");
    assert_eq!(err.fields["rule"], "mcp.deny");
    let err = call(&host, "mcp.srv.read", json!({"path": "a", "big": true})).unwrap_err();
    assert_eq!(err.message, "over budget");
    let lines = audit(dir.path());
    assert_eq!(
        (lines[0]["outcome"].clone(), lines[0]["rule"].clone()),
        (json!("violation"), json!("mcp.deny"))
    );
    assert_eq!(lines[1]["outcome"], "error");
}

#[test]
fn a_provider_result_is_truncated_and_audited_with_safe_arguments() {
    let (dir, host) = provider_host();
    let result = call(&host, "mcp.srv.read", json!({"path": "a", "mode": "long"})).unwrap();
    assert_eq!(result["truncated"], true);
    assert!(result["text"].as_str().unwrap().len() < 400 * 1024);
    assert!(result["full_output"].is_string());
    call(&host, "mcp.srv.read", json!({"path": "b", "mode": "secret", "token": SECRET})).unwrap();
    let raw = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(!raw.contains(SECRET) && !raw.contains("token"), "{raw}");
    let lines = audit(dir.path());
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["function"], "mcp.srv.read");
    assert_eq!(lines[1]["args"], json!({"path": "b"}));
    assert_eq!(lines[1]["outcome"], "ok");
}

#[test]
fn the_default_audit_arguments_are_only_names() {
    let (dir, host) = host(catalog_of(vec![tool(&["m"], "t")]), Redactor::default(), Some(Arc::new(Echo)));
    call(&host, "m.t", json!({"content": "FILE-CONTENTS", "path": "p"})).unwrap();
    let raw = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(!raw.contains("FILE-CONTENTS"), "{raw}");
}

// 6. The declaration budget counts what is printed.

fn tools_section(text: &str) -> &str {
    text.find("declare const tools: {").map_or("", |i| &text[i..])
}

#[test]
fn the_declared_section_never_exceeds_the_budget() {
    // Ten long namespace names: their `name: {` lines and indentation are part of the cost.
    let tools: Vec<_> =
        (0..10).map(|i| tool(&[&format!("very_long_namespace_name_number_{i}")], "go")).collect();
    let catalog = catalog_of(tools);
    for budget in (0..=400).step_by(3) {
        let text = catalog.declarations(budget);
        let section = tools_section(&text);
        assert!(section.encode_utf16().count() <= 4 * budget, "budget {budget}: {} chars", section.len());
    }
    let small =
        catalog_of((0..10).map(|i| tool(&[&format!("very_long_namespace_name_number_{i}")], "go")).collect());
    let at_90 = small.declarations(90);
    assert!(tools_section(&at_90).len() <= 360, "{at_90}");
}

#[test]
fn an_intermediate_budget_rotates_among_the_namespaces_cheapest_first() {
    // After draht's "fills the budget round-robin, cheapest first" (discovery.test.ts).
    let long = "Long ".repeat(200);
    let mut builder = CatalogBuilder::new();
    builder.add_tool(tool(&[], "read_notes"));
    for s in ["a", "b", "c"] {
        builder.add_tool(tool(&["mcp", "github"], s));
    }
    builder.add_tool(tool(&["mcp", "docs"], "search"));
    builder.add_tool(tool(&["mcp", "docs"], "long").description(&long));
    let catalog = builder.build().unwrap();
    let shown = |budget| {
        let text = catalog.declarations(budget);
        let section = tools_section(&text).to_owned();
        let count = |needle: &str| section.matches(needle).count();
        // (read_notes, docs, github)
        (
            count(" read_notes("),
            count(" search(") + count(" long("),
            count(" a(") + count(" b(") + count(" c("),
        )
    };
    let mut first_full_round = None;
    for budget in 0..2000 {
        let now = shown(budget);
        if first_full_round.is_none() && now.0 >= 1 && now.1 >= 1 && now.2 >= 1 {
            first_full_round = Some((budget, now));
        }
    }
    // Every group has its first tool before any group has a second, and the long one is last.
    assert_eq!(first_full_round.unwrap().1, (1, 1, 1));
    assert_eq!(shown(50_000), (1, 2, 3));
    let text = catalog.declarations(first_full_round.unwrap().0);
    assert!(tools_section(&text).contains(" search(") && !tools_section(&text).contains(" long("));
    // Always determinate.
    assert_eq!(catalog.declarations(170), catalog.declarations(170));
}

// 8. The runtime types say what api() takes.

#[test]
fn the_runtime_types_declare_the_object_forms_of_api() {
    for budget in [0, 1200] {
        let text = ToolCatalog::builtin().declarations(budget);
        assert!(text.contains("{ query: string; namespace?: string; limit?: number }"), "{text}");
        assert!(text.contains("{ namespace: string }"));
    }
    let _ = NamespaceInfo::new(&["x"]);
}
