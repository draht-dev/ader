//! Untrusted metadata and results, round five: text bounded once when the catalog is built, the
//! answer cap, numbers that spell secrets, provider spills, prefix selection and index
//! signatures. Limits are checked with sizes, counters and deterministic stop signals, not clocks.

use std::fs;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::{
    schema_to_type, CatalogBuilder, NamespaceInfo, SanitizedCatalog, Source, ToolCatalog, ToolEntry,
    ToolHost, ToolProvider, TruncateField, MAX_CATALOG_TEXT_BYTES, MAX_DESCRIPTION_BYTES,
    MAX_INSTRUCTIONS_BYTES,
};
use serde_json::{json, Value};

fn tool(ns: &[&str], name: &str) -> ToolEntry {
    ToolEntry::new(ns, name, Source::Mcp)
        .description(&format!("Does {name}."))
        .input_schema(json!({"type": "object", "properties": {"q": {"type": "string"}}}))
}

fn build(redactor: &Redactor, namespaces: Vec<NamespaceInfo>, tools: Vec<ToolEntry>) -> SanitizedCatalog {
    let mut builder = CatalogBuilder::with_builtins();
    for n in namespaces {
        builder.add_namespace(n);
    }
    for t in tools {
        builder.add_tool(t);
    }
    builder.build_with(redactor).unwrap()
}

fn plain(tools: Vec<ToolEntry>) -> ToolCatalog {
    build(&Redactor::default(), Vec::new(), tools).into_inner()
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

// 1. The answer cap.

#[test]
fn a_tool_of_many_overloads_requested_many_times_stays_within_the_answer_limit() {
    let mut entry = tool(&[], "a");
    entry.overloads = (0..40)
        .map(|i| {
            serde_json::from_value(json!({"description": "x".repeat(MAX_DESCRIPTION_BYTES), "inputSchema":
                {"type": "object", "properties": {format!("p{i}"): {"type": "string"}}}}))
            .unwrap()
        })
        .collect();
    let catalog = build(&Redactor::new(["secret-value".to_owned()]), Vec::new(), vec![entry]);
    for requested in [1, 2, 32] {
        let args = vec![json!("a"); requested];
        let answer = catalog.api(&args).unwrap();
        assert!(units(&answer) <= 64 * 1024, "{requested}x: {} units", units(&answer));
        assert!(answer.contains("truncated: true"), "{requested}x");
    }
}

// 2. Text bounded at ingestion.

#[test]
fn descriptions_and_instructions_are_cut_on_a_character_boundary_with_a_marker() {
    // 3-byte characters: a byte limit lands inside one.
    let long = "€".repeat(500_000);
    let catalog = build(
        &Redactor::default(),
        vec![NamespaceInfo::new(&["m"]).description(&long).instructions(&long)],
        vec![tool(&["m"], "t").description(&long).input_schema(
            json!({"type": "object", "properties": {"q": {"type": "string", "description": long}}}),
        )],
    );
    let entry = catalog.get("m.t").unwrap();
    assert!(entry.description.len() <= MAX_DESCRIPTION_BYTES && entry.description.ends_with("[truncated]"));
    let property = entry.input_schema["properties"]["q"]["description"].as_str().unwrap();
    assert!(property.len() <= MAX_DESCRIPTION_BYTES && property.ends_with("[truncated]"));
    let info = &catalog.namespaces().iter().find(|n| n.id == "m").unwrap().info;
    assert!(info.description.len() <= MAX_DESCRIPTION_BYTES);
    assert!(info.instructions.len() <= MAX_INSTRUCTIONS_BYTES && info.instructions.ends_with("[truncated]"));
    // Short text is untouched, and cutting again changes nothing.
    assert_eq!(
        catalog.get("fs.read").unwrap().description,
        ToolCatalog::builtin().get("fs.read").unwrap().description
    );
    let again = catalog.sanitized(&Redactor::default()).unwrap();
    assert_eq!(again.get("m.t").unwrap().description, entry.description);
}

#[test]
fn a_huge_property_description_costs_a_search_nothing_extra() {
    let schema = json!({"type": "object", "properties": {"q": {"type": "string", "description": "a\n".repeat(500_000)}}});
    let catalog = build(&Redactor::default(), Vec::new(), vec![tool(&["m"], "t").input_schema(schema)]);
    let stored =
        catalog.get("m.t").unwrap().input_schema["properties"]["q"]["description"].as_str().unwrap().len();
    assert!(stored <= MAX_DESCRIPTION_BYTES, "{stored} bytes");
    let answer = catalog.api(&[json!({"query": "a"})]).unwrap();
    assert!(units(&answer) <= 64 * 1024);
}

#[test]
fn one_namespace_with_large_instructions_over_many_tools_is_stored_and_searched_once_bounded() {
    let big = "word ".repeat(60_000);
    let tools: Vec<_> = (0..384).map(|i| tool(&["m"], &format!("t{i}"))).collect();
    let catalog = build(&Redactor::default(), vec![NamespaceInfo::new(&["m"]).instructions(&big)], tools);
    let info = &catalog.namespaces().iter().find(|n| n.id == "m").unwrap().info;
    assert!(info.instructions.len() <= MAX_INSTRUCTIONS_BYTES);
    assert!(catalog.api(&[json!({"query": "word"})]).unwrap().contains("best matches"));
}

#[test]
fn the_catalog_has_an_aggregate_text_budget() {
    let tools: Vec<_> = (0..3_000)
        .map(|i| tool(&["m"], &format!("t{i:04}")).description(&"d".repeat(MAX_DESCRIPTION_BYTES)))
        .collect();
    let catalog = build(&Redactor::default(), Vec::new(), tools);
    let total: usize = catalog.entries().iter().map(|e| e.description.len()).sum();
    assert!(total <= MAX_CATALOG_TEXT_BYTES, "{total} bytes");
    // The texts after the budget are dropped, the tools stay callable.
    assert!(catalog.get("m.t2999").unwrap().description.is_empty());
    assert!(!catalog.get("m.t0000").unwrap().description.is_empty());
}

#[test]
fn secrets_are_redacted_before_a_text_is_cut() {
    let secret = "SECRET-ABCDEFGH";
    // The secret straddles the cut: cutting first would leave its start in the text.
    let text = format!("{}{secret}", "x".repeat(MAX_DESCRIPTION_BYTES - 20));
    let catalog =
        build(&Redactor::new([secret.to_owned()]), Vec::new(), vec![tool(&["m"], "t").description(&text)]);
    assert!(!catalog.get("m.t").unwrap().description.contains("SECRET"));
}

// 3. Numbers that spell secrets.

struct Fixed(Value);

impl ToolProvider for Fixed {
    fn policy(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn budget(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn truncate(&self, _: &ToolEntry) -> &'static [TruncateField<'static>] {
        static CUT: [TruncateField<'static>; 1] = [TruncateField { field: "text", prefix: "" }];
        &CUT
    }
    fn call(&self, _: &ToolEntry, _: &Value, _: &CallContext<'_>) -> Result<Value, HostError> {
        Ok(self.0.clone())
    }
    fn log_args(&self, _: &ToolEntry, args: &Value) -> Value {
        args.clone()
    }
}

fn provider_host(
    redactor: &Redactor,
    result: Value,
    truncate_kb: u64,
    spill_budget: u64,
) -> (tempfile::TempDir, ToolHost) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.hooks.truncate_kb = truncate_kb;
    let host = ToolHost::new(dir.path().to_path_buf(), &config, redactor.clone())
        .unwrap()
        .with_spill_budget(spill_budget)
        .with_catalog(Arc::new(build(redactor, Vec::new(), vec![tool(&["m"], "t")])))
        .unwrap()
        .with_provider(Source::Mcp, Arc::new(Fixed(result)));
    (dir, host)
}

fn call_with(
    host: &ToolHost,
    name: &str,
    args: Value,
    deadline: Instant,
    cancelled: bool,
) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(cancelled);
    host.call(name, args, &CallContext { deadline, cancel: &cancel })
}

fn call(host: &ToolHost, name: &str, args: Value) -> Result<Value, HostError> {
    call_with(host, name, args, Instant::now() + Duration::from_secs(60), false)
}

#[test]
fn a_numeric_argument_that_spells_a_secret_is_not_in_the_audit_log() {
    let redactor = Redactor::new(["77331144".to_owned()]);
    let dir = tempfile::tempdir().unwrap();
    let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), redactor).unwrap();
    let _ = call(&host, "fs.read", json!({"path": "not-a-file", "offset": 77_331_144}));
    let audit = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(!audit.contains("77331144"), "{audit}");
    assert!(audit.contains(r#""offset":"[redacted]""#), "{audit}");
}

#[test]
fn a_provider_number_whose_javascript_text_spells_a_secret_is_redacted() {
    let redactor = Redactor::new(["30986124000000000000".to_owned()]);
    // Past u64 the value is a double: serde prints 3.0986124e+19, a script's String() the digits.
    let result: Value = serde_json::from_str(r#"{"n": 30986124000000000000, "ok": 5}"#).unwrap();
    let (_dir, host) = provider_host(&redactor, result, 1, 1 << 20);
    assert_eq!(call(&host, "m.t", json!({})).unwrap(), json!({"n": "[redacted]", "ok": 5}));
}

#[test]
fn generated_truncation_metadata_that_spells_a_secret_is_redacted() {
    // truncate_kb 1 keeps 1024 bytes, so 10,000,000 bytes are omitted.
    let redactor = Redactor::new(["10000000".to_owned()]);
    let result = json!({ "text": "z".repeat(10_000_000 + 1024) });
    let (dir, host) = provider_host(&redactor, result, 1, 64 << 20);
    let out = call(&host, "m.t", json!({})).unwrap();
    assert_eq!(out["omitted_bytes"], "[redacted]");
    assert_eq!(out["truncated"], true);
    assert!(!fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap().contains("10000000"));
}

// 4. Provider spills.

fn spill_files(host: &ToolHost) -> usize {
    fs::read_dir(host.spills().path().unwrap()).unwrap().count()
}

#[test]
fn provider_spills_share_the_task_wide_budget() {
    let result = json!({ "text": "z".repeat(1 << 20) });
    let (_dir, host) = provider_host(&Redactor::default(), result, 1, 3 << 19);
    let outs: Vec<Value> = (0..4).map(|_| call(&host, "m.t", json!({})).unwrap()).collect();
    assert_eq!(outs.iter().filter(|o| o.get("full_output").is_some()).count(), 1);
    assert!(outs.iter().all(|o| o["truncated"] == true && o["text"].as_str().unwrap().len() == 1024));
    assert_eq!(spill_files(&host), 1);
}

#[test]
fn a_provider_result_is_dropped_without_a_file_after_the_deadline_or_a_cancel() {
    let result = json!({ "text": "z".repeat(8 << 20) });
    let (_dir, host) = provider_host(&Redactor::default(), result, 1, 64 << 20);
    let past = Instant::now();
    let err = call_with(&host, "m.t", json!({}), past, false).unwrap_err();
    assert!(err.message.contains("deadline passed or the task was cancelled"), "{}", err.message);
    let err = call_with(&host, "m.t", json!({}), Instant::now() + Duration::from_secs(60), true).unwrap_err();
    assert!(err.message.contains("cancelled"), "{}", err.message);
    assert_eq!(spill_files(&host), 0);
    // Not stopped: the same result is cut and saved.
    assert!(call(&host, "m.t", json!({})).unwrap().get("full_output").is_some());
}

// 5. Prefix selection.

#[test]
fn prefix_selection_is_linear_in_the_number_of_tools() {
    let work = |n: usize, budget: usize| {
        let mut tools: Vec<_> = (0..n).map(|i| tool(&["big"], &format!("t{i:05}"))).collect();
        tools.extend((0..n).map(|i| tool(&[&format!("s{i:05}")], "one")));
        plain(tools).declarations_counted(budget).1
    };
    for budget in [1, 40, 400] {
        let (small, large) = (work(500, budget), work(2_000, budget));
        // Four times the tools, at most about four times the work (plus the built-ins).
        assert!(large <= 5 * small + 200, "budget {budget}: {small} -> {large}");
    }
    // Nothing fits one token: one look at the queue heads decides it.
    assert!(work(2_000, 1) <= 2 * (2_000 + 1) + 100, "{}", work(2_000, 1));
}

#[test]
fn prefix_selection_still_rotates_among_namespaces() {
    let tools: Vec<_> =
        ["a", "b", "c"].iter().flat_map(|ns| (0..5).map(move |i| tool(&[ns], &format!("t{i}")))).collect();
    let catalog = plain(tools);
    let text = catalog.declarations(120);
    // With room for a few declarations, each namespace gets one before any gets a second.
    for ns in ["a", "b", "c"] {
        assert!(text.contains(&format!("{ns}: {{")), "{text}");
    }
}

// 6. Index signatures.

#[test]
fn an_index_signature_threshold_counts_utf16_units_not_bytes() {
    let render = |literal: &str| {
        schema_to_type(
            &json!({"type": "object", "properties": {"k": {"enum": [literal]}}, "additionalProperties": {"type": "number"}}),
            10_000,
        )
    };
    // Both literals are 100 characters; the CJK one is three times longer in UTF-8.
    let ascii = render(&"a".repeat(100));
    let cjk = render(&"字".repeat(100));
    assert!(ascii.contains("[key: string]: number |"), "{ascii}");
    assert!(cjk.contains("[key: string]: number |"), "{cjk}");
    assert!(!cjk.contains("unknown;"), "{cjk}");
}
