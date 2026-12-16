//! Untrusted catalog metadata, arguments and provider behaviour: secrets in generated names and
//! literals, bounded and cancellable schema work, depth, provider panics, key collisions,
//! namespace allocation and the size of `api()` answers. Limits are checked with work counters
//! and deterministic stop signals, not clocks.

use std::cell::Cell;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::ProjectAccess;
use ader_tools::{
    schema_to_type, schema_work, schema_work_until, CatalogBuilder, CatalogError, NamespaceInfo,
    SanitizedCatalog, Source, ToolCatalog, ToolEntry, ToolHost, ToolProvider, TruncateField,
};
use serde_json::{json, Map, Value};

fn tool(ns: &[&str], name: &str) -> ToolEntry {
    ToolEntry::new(ns, name, Source::Mcp)
        .description(&format!("Does {name}."))
        .input_schema(json!({"type": "object", "properties": {"q": {"type": "string"}}}))
}

fn catalog_of(tools: Vec<ToolEntry>) -> ToolCatalog {
    let mut builder = CatalogBuilder::with_builtins();
    for t in tools {
        builder.add_tool(t);
    }
    builder.build().unwrap()
}

fn build(redactor: &Redactor, tools: Vec<ToolEntry>) -> Result<SanitizedCatalog, CatalogError> {
    let mut builder = CatalogBuilder::with_builtins();
    for t in tools {
        builder.add_tool(t);
    }
    builder.build_with(redactor)
}

fn host_for(
    tools: Vec<ToolEntry>,
    redactor: &Redactor,
    provider: Arc<dyn ToolProvider>,
    truncate_kb: u64,
) -> (tempfile::TempDir, ToolHost) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.hooks.truncate_kb = truncate_kb;
    let host = ToolHost::new(dir.path().to_path_buf(), &config, redactor.clone())
        .unwrap()
        .with_catalog(Arc::new(build(redactor, tools).unwrap()))
        .unwrap()
        .with_provider(Source::Mcp, provider);
    (dir, host)
}

fn call(host: &ToolHost, name: &str, args: Value) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(name, args, &CallContext::new(Instant::now() + Duration::from_secs(30), &cancel))
}

fn audit(dir: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(dir.join(".ader/audit.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

// 1. Identifiers and literals.

#[test]
fn a_name_that_normalizes_to_a_secret_is_refused_in_every_entry_point() {
    let secret = "dummy_marker_999";
    let redactor = Redactor::new([secret.to_owned()]);
    for entry in [tool(&["srv"], "dummy-marker-999"), tool(&["dummy-marker-999"], "t")] {
        let err = build(&redactor, vec![entry.clone()]).unwrap_err();
        assert_eq!(err, CatalogError::Secret);
        assert!(!err.to_string().contains(secret));
        // A catalog built without knowing the secret is refused when sanitized later.
        let plain = catalog_of(vec![entry]);
        assert!(plain.ids().iter().any(|id| id.contains(secret)), "the test needs the leak to exist");
        assert_eq!(plain.sanitized(&redactor).unwrap_err(), CatalogError::Secret);
    }
    let mut builder = CatalogBuilder::new();
    builder.add_namespace(NamespaceInfo::new(&["dummy-marker-999"]));
    assert_eq!(builder.build_with(&redactor).unwrap_err(), CatalogError::Secret);
    // A clash number can complete a secret too.
    let numbered = Redactor::new(["a_long_tool_name_2".to_owned()]);
    let entries = vec![tool(&["m"], "a-long-tool-name"), tool(&["m"], "a_long_tool_name")];
    assert_eq!(build(&numbered, entries).unwrap_err(), CatalogError::Secret);
}

#[test]
fn numeric_literals_and_pieces_that_form_a_secret_are_not_rendered() {
    let redactor = Redactor::new(["1234567890123456".to_owned(), "[12345678,9012345]".to_owned()]);
    let schema = json!({"type": "object", "properties": {
        "a": {"type": "integer", "default": 1234567890123456_i64, "minimum": 1234567890123456_i64},
        "b": {"enum": [1234567890123456_i64, 5, true, null]},
        "c": {"const": [12345678, 9012345]},
    }});
    let catalog = build(&redactor, vec![tool(&["m"], "t").input_schema(schema)]).unwrap();
    let shown = catalog.declarations(100_000) + &catalog.api(&[json!("m.t")]).unwrap();
    assert!(!shown.contains("1234567890123456") && !shown.contains("[12345678,9012345]"), "{shown}");
    assert!(shown.contains("[redacted]"), "{shown}");
    assert!(!format!("{:?}", catalog.entries()).contains("1234567890123456"));
}

#[test]
fn a_catalog_sanitized_for_other_secrets_is_sanitized_again_by_the_host() {
    let secret = "late-secret-value";
    let entry = tool(&["m"], "t").description(&format!("uses {secret}"));
    let catalog = Arc::new(build(&Redactor::default(), vec![entry]).unwrap());
    assert!(catalog.declarations(100_000).contains(secret));
    let redactor = Redactor::new([secret.to_owned()]);
    let host = ToolHost::new(tempfile::tempdir().unwrap().keep(), &Config::default(), redactor)
        .unwrap()
        .with_catalog(catalog)
        .unwrap();
    assert!(!host.catalog().declarations(100_000).contains(secret));
    assert!(!host.catalog().api(&[json!("m.t")]).unwrap().contains(secret));
}

// 2. Truncation descriptors.

struct Big {
    ran: AtomicUsize,
    key: &'static str,
    truncate: &'static [TruncateField<'static>],
}

impl ToolProvider for Big {
    fn project_access(&self, _tool: &ToolEntry) -> ProjectAccess {
        ProjectAccess::None
    }

    fn policy(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn budget(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn truncate(&self, _: &ToolEntry) -> &'static [TruncateField<'static>] {
        self.truncate
    }
    fn call(&self, _: &ToolEntry, _: &Value, _: &CallContext<'_>) -> Result<Value, HostError> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ self.key: "z".repeat(222_222) }))
    }
}

#[test]
fn a_descriptor_whose_prefix_is_a_secret_is_refused_and_the_tool_does_not_run() {
    static DESC: [TruncateField<'static>; 1] =
        [TruncateField { field: "text", prefix: "secretpx-01234567890123456" }];
    let redactor = Redactor::new(["secretpx-01234567890123456".to_owned()]);
    let provider = Arc::new(Big { ran: AtomicUsize::new(0), key: "text", truncate: &DESC });
    let (dir, host) = host_for(vec![tool(&["m"], "t")], &redactor, provider.clone(), 1);
    let err = call(&host, "m.t", json!({})).unwrap_err();
    assert!(err.message.contains("invalid truncation field"), "{}", err.message);
    assert_eq!(provider.ran.load(Ordering::SeqCst), 0);
    assert!(!fs::read_to_string(dir.path().join(".ader/audit.jsonl"))
        .unwrap()
        .contains("secretpx-01234567890123456"));
    assert_eq!(audit(dir.path()).len(), 1);
}

#[test]
fn a_truncation_field_named_after_a_secret_is_still_cut_for_the_script() {
    static DESC: [TruncateField<'static>; 1] =
        [TruncateField { field: "key-topsecret-value-01234567890123456", prefix: "" }];
    let redactor = Redactor::new(["topsecret-value-01234567890123456".to_owned()]);
    let provider = Arc::new(Big {
        ran: AtomicUsize::new(0),
        key: "key-topsecret-value-01234567890123456",
        truncate: &DESC,
    });
    let (_dir, host) = host_for(vec![tool(&["m"], "t")], &redactor, provider, 1);
    let result = call(&host, "m.t", json!({})).unwrap();
    let text = result.to_string();
    assert!(text.len() < 4096 && !text.contains("topsecret-value-01234567890123456"), "{} bytes", text.len());
    assert_eq!(result["truncated"], true);
}

// 3. One shared work budget, observed cancellation.

#[test]
fn an_enum_of_hundreds_of_thousands_of_integers_costs_a_bounded_amount() {
    let values: Vec<Value> = (0..400_000).map(Value::from).collect();
    let (text, work) = schema_work(&json!({"enum": values}), 16_000);
    assert_eq!(text, "unknown");
    assert!(work <= 40_000, "{work} units");
}

#[test]
fn work_is_shared_between_literals_collections_and_nodes() {
    // Each part is under the budget alone; together they are not, and the total stays bounded.
    let enums: Vec<Value> = (0..30_000).map(Value::from).collect();
    let props: Map<String, Value> =
        (0..30_000).map(|i| (format!("p{i}"), json!({"type": "string"}))).collect();
    let schema = json!({"anyOf": [{"enum": enums}, {"type": "object", "properties": props}]});
    let (_, work) = schema_work(&schema, 16_000);
    assert!(work <= 40_000, "{work} units");
}

#[test]
fn a_stop_signal_ends_a_huge_collection_after_a_bounded_amount_of_work() {
    let props: Map<String, Value> =
        (0..30_000).map(|i| (format!("p{i}"), json!({"type": "string"}))).collect();
    let schema = json!({"type": "object", "properties": props});
    let polls = Cell::new(0usize);
    // Fires on the third poll, so the work done before it is what a late cancel costs.
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() >= 3
    };
    let (text, work) = schema_work_until(&schema, 16_000, &stop);
    assert_eq!(text, "unknown");
    assert!(polls.get() <= 3, "{} polls", polls.get());
    assert!(work <= 30_000 + 4 * 64, "{work} units");
    // A collection past the budget is refused without iterating at all, stop signal or not.
    let huge: Map<String, Value> = (0..70_000).map(|i| (format!("p{i}"), json!(true))).collect();
    let (_, work) = schema_work_until(&json!({"type": "object", "properties": huge}), 16_000, &|| true);
    assert!(work <= 64, "{work} units");
}

#[test]
fn discovery_stops_inside_a_long_rendering_and_between_matches() {
    let props: Map<String, Value> =
        (0..5_000).map(|i| (format!("p{i:05}"), json!({"type": "string"}))).collect();
    let catalog =
        catalog_of(vec![tool(&["x"], "big").input_schema(json!({"type": "object", "properties": props}))]);
    let polls = Cell::new(0usize);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() > 5
    };
    assert!(catalog.api_until(&[json!("x.big")], &stop).is_err());
}

// 4. Depth.

fn deep_array(levels: usize) -> Value {
    let mut value = json!(1);
    for _ in 0..levels {
        value = Value::Array(vec![value]);
    }
    value
}

#[test]
fn a_ten_thousand_level_schema_is_bounded_when_registered_and_sanitizing_cloning_and_dropping_do_not_recurse()
{
    let secret = "deep-secret-value";
    let result = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || {
            let redactor = Redactor::new([secret.to_owned()]);
            let deep_schema = || {
                let mut schema = json!({"type": "object", "properties": {"d": {"const": 0}}});
                schema["properties"]["d"]["const"] = deep_array(10_000);
                schema
            };
            // `add_tool` cuts the deep value and takes it apart; the test never drops it.
            let mut builder = CatalogBuilder::new();
            builder.add_tool(ToolEntry::new(&["m"], "t", Source::Mcp).input_schema(deep_schema()));
            // A refusal drops the builder too.
            let mut refused = CatalogBuilder::new();
            let mut bad = ToolEntry::new(&["m"], "", Source::Mcp);
            bad.input_schema = deep_schema();
            refused.add_tool(bad);
            let refusal = refused.build_with(&redactor).unwrap_err();
            let catalog = builder.build_with(&redactor).unwrap();
            let again = catalog.sanitized(&redactor).unwrap();
            let cloned = again.clone();
            let text = cloned.declarations(100_000);
            drop((catalog, again, cloned));
            (refusal, text)
        })
        .unwrap()
        .join()
        .expect("no step may overflow the stack");
    assert_eq!(result.0, CatalogError::EmptyName);
    assert!(result.1.contains("[[[[") && result.1.contains("{}"), "{}", result.1);
}

// 5. Provider panics.

struct Panics {
    at: &'static str,
    calls: AtomicUsize,
}

impl ToolProvider for Panics {
    fn project_access(&self, _tool: &ToolEntry) -> ProjectAccess {
        ProjectAccess::None
    }

    fn policy(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        if self.at == "policy" {
            panic!("payload PAYLOAD-TEXT");
        }
        Ok(())
    }
    fn budget(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn log_args(&self, _: &ToolEntry, _: &Value) -> Value {
        if self.at == "log_args" {
            panic!("payload PAYLOAD-TEXT");
        }
        Value::Null
    }
    fn truncate(&self, _: &ToolEntry) -> &'static [TruncateField<'static>] {
        if self.at == "truncate" {
            panic!("payload PAYLOAD-TEXT");
        }
        &[]
    }
    fn call(&self, _: &ToolEntry, _: &Value, _: &CallContext<'_>) -> Result<Value, HostError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.at == "call" {
            panic!("payload PAYLOAD-TEXT");
        }
        Ok(json!({}))
    }
}

#[test]
fn a_provider_panic_in_any_step_is_audited_generic_and_disables_the_provider() {
    for at in ["log_args", "truncate", "policy", "call"] {
        let provider = Arc::new(Panics { at, calls: AtomicUsize::new(0) });
        let (dir, host) = host_for(vec![tool(&["m"], "t")], &Redactor::default(), provider.clone(), 1);
        let first = call(&host, "m.t", json!({})).unwrap_err();
        assert_eq!(first.name, "ProviderPanic", "{at}");
        assert!(!first.message.contains("PAYLOAD-TEXT"), "{at}: {}", first.message);
        let calls_after_panic = provider.calls.load(Ordering::SeqCst);
        // Later calls fail at once without running any provider code.
        let second = call(&host, "m.t", json!({})).unwrap_err();
        assert_eq!(second.name, "ProviderDisabled", "{at}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), calls_after_panic, "{at}");
        let lines = audit(dir.path());
        assert_eq!(lines.len(), 2, "{at}");
        assert!(lines.iter().all(|l| l["function"] == "m.t" && l["outcome"] == "error"), "{at}: {lines:?}");
        // Built-in tools are unaffected.
        assert!(call(&host, "fs.list", json!({"path": "."})).is_ok(), "{at}");
    }
}

// 6. Key collisions.

#[test]
fn schema_keys_that_collide_once_redacted_are_refused_without_naming_them() {
    let redactor = Redactor::new(["supersecret-1-01234567890123456".to_owned()]);
    for props in [
        json!({"supersecret-1-01234567890123456": {"type": "string"}, "[redacted]": {"type": "number"}}),
        json!({"a-supersecret-1-01234567890123456": {"type": "string"}, "a-[redacted]": {"type": "number"}}),
    ] {
        let schema = json!({"type": "object", "properties": props});
        let err = build(&redactor, vec![tool(&["m"], "t").input_schema(schema)]).unwrap_err();
        assert_eq!(err, CatalogError::KeyCollision);
        assert!(!err.to_string().contains("supersecret") && !err.to_string().contains("redacted]"));
    }
    // One secret-named key alone is renamed, not refused.
    let schema =
        json!({"type": "object", "properties": {"supersecret-1-01234567890123456": {"type": "string"}}});
    assert!(build(&redactor, vec![tool(&["m"], "t").input_schema(schema)]).is_ok());
}

// 7. Namespace allocation.

#[test]
fn thousands_of_namespaces_are_assigned_in_linear_work_and_sanitizing_reuses_them() {
    let n = 9_600;
    let catalog = catalog_of((0..n).map(|i| tool(&[&format!("ns{i}")], "t")).collect());
    assert!(catalog.assignment_work() <= 12 * n, "{} units", catalog.assignment_work());
    let sanitized = catalog.sanitized(&Redactor::new(["unused-secret".to_owned()])).unwrap();
    assert_eq!(sanitized.assignment_work(), 0);
    assert_eq!(sanitized.ids(), catalog.ids());
    let colliding =
        catalog_of((0..2_000).map(|i| tool(&["x"], &format!("{}-{i}", "n".repeat(300)))).collect());
    assert!(colliding.assignment_work() <= 12 * 2_000, "{} units", colliding.assignment_work());
}

// 8. Discovery amplification.

fn case_variant(i: usize) -> String {
    // 100 characters; never all lowercase, so no variant is the exact identifier of the query.
    (0..100).map(|b| if b < 20 && (i + 1) >> b & 1 == 1 { 'A' } else { 'a' }).collect()
}

#[test]
fn loose_matches_are_bounded_in_size_and_marked_truncated() {
    let tools: Vec<_> =
        (0..512).map(|i| tool(&["x"], &case_variant(i)).description(&"d".repeat(1024))).collect();
    let catalog = catalog_of(tools);
    let query = format!("x.{}", "a".repeat(100));
    let answer = catalog.api(&[json!(query)]).unwrap();
    let units = answer.encode_utf16().count();
    assert!(units <= 64 * 1024 + 300, "{units} units");
    assert!(
        answer.contains("truncated: true") && answer.contains("api({ query"),
        "{}",
        &answer[answer.len() - 200..]
    );
    // A small answer is not marked.
    assert!(!catalog.api(&[json!("fs.read")]).unwrap().contains("truncated: true"));
    // Cancellation is observed between matches.
    let polls = Cell::new(0usize);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() > 3
    };
    assert!(catalog.api_until(&[json!(query)], &stop).is_err());
}

// 9. Reserved root.

#[test]
fn a_top_level_namespace_called_tools_is_refused() {
    let err = build(&Redactor::default(), vec![tool(&["tools"], "x")]).unwrap_err();
    assert_eq!(err, CatalogError::Reserved);
    let mut builder = CatalogBuilder::new();
    builder.add_namespace(NamespaceInfo::new(&["tools", "inner"]));
    assert_eq!(builder.build().unwrap_err(), CatalogError::Reserved);
    // A tool of that name, and a nested namespace of that name, are plain identifiers.
    let catalog = catalog_of(vec![tool(&[], "tools"), tool(&["m", "tools"], "x")]);
    for id in catalog.ids() {
        assert!(catalog.api(&[json!(id.clone())]).unwrap().contains(&format!("tools.{id}(")), "{id}");
    }
}

// 10. One unit: UTF-16 code units.

#[test]
fn cjk_text_counts_in_utf16_units_not_bytes() {
    // 6,000 characters are 18,000 bytes but 6,000 units, well inside a 16,000 unit limit.
    let cjk = "漢".repeat(6_000);
    let text = schema_to_type(&json!({"const": cjk}), 16_000);
    assert_eq!(text, format!("\"{cjk}\""));
    // 9,000 astral characters are 18,000 units and do not fit.
    assert_eq!(schema_to_type(&json!({"const": "𠀀".repeat(9_000)}), 16_000), "unknown");
    // The same holds for a 25-character CJK default tag (80 units allowed).
    let tag =
        schema_to_type(&json!({"properties": {"p": {"type": "string", "default": "漢".repeat(30)}}}), 1_000);
    assert!(tag.contains("@default"), "{tag}");
}
