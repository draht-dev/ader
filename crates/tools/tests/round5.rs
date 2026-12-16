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
    let secret = "SECRET-ABCDEFGH-01";
    // The cut falls 7 bytes into the secret: cutting first would leave "SECRET-" of it in the text.
    let text = format!("{}{secret}", "x".repeat(MAX_DESCRIPTION_BYTES - 7));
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
    let redactor = Redactor::new(["7733114477331144".to_owned()]);
    let dir = tempfile::tempdir().unwrap();
    let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), redactor).unwrap();
    let _ = call(&host, "fs.read", json!({"path": "not-a-file", "offset": 7_733_114_477_331_144_u64}));
    let audit = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(!audit.contains("7733114477331144"), "{audit}");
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

// Round 5, second pass: the last step before anything leaves the host.

#[test]
fn a_provider_supplied_full_output_never_survives_a_cut() {
    // The spill budget is spent, so no file is saved: the provider's own key must not stay.
    let result = json!({ "text": "z".repeat(5_000), "full_output": "../../etc/passwd" });
    let (_dir, host) = provider_host(&Redactor::default(), result, 1, 0);
    let out = call(&host, "m.t", json!({})).unwrap();
    assert_eq!(out["truncated"], true);
    assert!(out.get("full_output").is_none(), "{out}");
}

#[test]
fn a_secret_that_spells_marker_text_does_not_mangle_the_truncation_marker() {
    let mut entry = tool(&[], "a");
    entry.overloads = (0..40)
        .map(|i| {
            serde_json::from_value(json!({"description": "x".repeat(MAX_DESCRIPTION_BYTES), "inputSchema":
                {"type": "object", "properties": {format!("p{i}"): {"type": "string"}}}}))
            .unwrap()
        })
        .collect();
    let redactor = Redactor::new(["its size".to_owned()]);
    let catalog = build(&redactor, Vec::new(), vec![entry]);
    // Through the host, whose pipeline redacts the answer itself.
    let dir = tempfile::tempdir().unwrap();
    let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), redactor)
        .unwrap()
        .with_catalog(Arc::new(catalog.clone()))
        .unwrap();
    let hosted = call(&host, "@api", json!({ "names": ["a"] })).unwrap();
    let hosted = hosted.as_str().unwrap();
    assert!(hosted.contains("reached its size limit") && units(hosted) <= 64 * 1024);
    let answer = catalog.api(&[json!("a")]).unwrap();
    assert!(units(&answer) <= 64 * 1024, "{} units", units(&answer));
    assert!(answer.ends_with("use api({ query, namespace })"), "{}", &answer[answer.len() - 120..]);
    assert!(answer.contains("reached its size limit"));
    assert_eq!(answer.matches("truncated: true").count(), 1);
    assert!(!answer.contains("reached [redacted]"));
}

#[test]
fn the_host_holds_a_discovery_answer_to_the_limit_after_its_own_redaction() {
    // The rendered doc comments spell both secrets, which the catalog's texts do not.
    let redactor = Redactor::new(["\n * abcd".to_owned(), "efghijkl[".to_owned()]);
    let tools: Vec<_> =
        (0..21).map(|i| tool(&["m"], &format!("t{i}")).description(&"abcdefghijkl\n".repeat(300))).collect();
    let dir = tempfile::tempdir().unwrap();
    let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), redactor.clone())
        .unwrap()
        .with_catalog(Arc::new(build(&redactor, Vec::new(), tools)))
        .unwrap();
    let names: Vec<_> = (0..21).map(|i| format!("m.t{i}")).collect();
    let out = call(&host, "@api", json!({ "names": names })).unwrap();
    let text = out.as_str().unwrap();
    assert!(units(text) <= 64 * 1024, "{} units", units(text));
    assert!(text.ends_with("use api({ query, namespace })"));
}

#[test]
fn brief_search_hits_read_a_huge_schema_only_as_far_as_the_budget_goes() {
    let properties: serde_json::Map<String, Value> =
        (0..70_000).map(|i| (format!("p{i:06}"), json!({"type": "string"}))).collect();
    let big = tool(&["m"], "zbig")
        .description("zebra zebra zebra zebra zebra zebra zebra zebra")
        .input_schema(json!({"type": "object", "properties": properties}));
    let tools = vec![
        tool(&["m"], "za").description("zebra"),
        tool(&["m"], "zb").description("zebra"),
        tool(&["m"], "zc").description("zebra"),
        big,
    ];
    let catalog = build(&Redactor::default(), Vec::new(), tools);
    let answer = catalog.api(&[json!({"query": "zebra", "limit": 10})]).unwrap();
    let listed = answer.matches("p0").count();
    assert!(listed > 0 && listed <= 5_000, "{listed} parameters listed");
}

#[test]
fn cut_texts_do_not_keep_the_allocation_of_the_original() {
    let tools: Vec<_> =
        (0..300).map(|i| tool(&["m"], &format!("t{i:03}")).description(&"d".repeat(64 * 1024))).collect();
    let catalog = build(&Redactor::default(), Vec::new(), tools);
    let (len, capacity) = catalog
        .entries()
        .iter()
        .fold((0, 0), |(l, c), e| (l + e.description.len(), c + e.description.capacity()));
    assert!(len > 0 && capacity <= len + 300 * 16, "{len} bytes in {capacity} of capacity");
}

// Round 5, third pass.

struct TwoFields(Value);

impl ToolProvider for TwoFields {
    fn policy(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn budget(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn truncate(&self, _: &ToolEntry) -> &'static [TruncateField<'static>] {
        static CUT: [TruncateField<'static>; 2] = [
            TruncateField { field: "text", prefix: "" },
            TruncateField { field: "details", prefix: "details_" },
        ];
        &CUT
    }
    fn call(&self, _: &ToolEntry, _: &Value, _: &CallContext<'_>) -> Result<Value, HostError> {
        Ok(self.0.clone())
    }
}

#[test]
fn cutting_any_field_strips_every_reserved_key_the_provider_supplied() {
    let result = json!({
        "text": "short", "details": "d".repeat(1025),
        "full_output": "evil", "omitted_bytes": 5, "truncated": false,
        "details_full_output": "evil2", "details_omitted_bytes": 9,
    });
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.hooks.truncate_kb = 1;
    let host = ToolHost::new(dir.path().to_path_buf(), &config, Redactor::default())
        .unwrap()
        .with_spill_budget(0)
        .with_catalog(Arc::new(build(&Redactor::default(), Vec::new(), vec![tool(&["m"], "t")])))
        .unwrap()
        .with_provider(Source::Mcp, Arc::new(TwoFields(result)));
    let out = call(&host, "m.t", json!({})).unwrap();
    assert_eq!(out["truncated"], true);
    assert_eq!(out["details_omitted_bytes"], 1);
    for key in ["full_output", "omitted_bytes", "details_full_output"] {
        assert!(out.get(key).is_none(), "{key}: {out}");
    }
}

#[test]
fn brief_hits_count_every_visited_element_and_poll_while_reading_required() {
    let polls = |required: Value| {
        let big = tool(&["m"], "zc").description("zebra").input_schema(
            json!({"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": "string"}}, "required": required}),
        );
        let tools =
            vec![tool(&["m"], "za").description("zebra"), tool(&["m"], "zb").description("zebra"), big];
        let catalog = build(&Redactor::default(), Vec::new(), tools);
        let count = std::cell::Cell::new(0usize);
        let stop = || {
            count.set(count.get() + 1);
            false
        };
        let answer = catalog.api_until(&[json!({"query": "zebra", "limit": 10})], &stop).unwrap();
        assert!(answer.contains("m.zc("), "{answer}");
        count.get()
    };
    let mut nulls = vec![Value::Null; 69_999];
    nulls.push(json!("a"));
    let (base, many) = (polls(json!([])), polls(Value::Array(nulls)));
    // 5,000 elements of the shared budget are visited and polled every 64, nulls included.
    assert!(many >= base + 70, "{base} -> {many}");
}

#[test]
fn discovery_is_not_a_success_when_masking_runs_past_the_deadline() {
    // Rendering is quick; masking the answer against many secrets is not.
    let secrets: Vec<String> = (0..80_000).map(|i| format!("never-in-text-{i:08}")).collect();
    let redactor = Redactor::new(secrets);
    let tools: Vec<_> = (0..16)
        .map(|i| tool(&["m"], &format!("t{i}")).description(&"d".repeat(MAX_DESCRIPTION_BYTES)))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), redactor.clone())
        .unwrap()
        .with_catalog(Arc::new(build(&redactor, Vec::new(), tools)))
        .unwrap();
    let names: Vec<_> = (0..16).map(|i| format!("m.t{i}")).collect();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(150);
    let result = call_with(&host, "@api", json!({ "names": names }), deadline, false);
    assert!(
        started.elapsed() > Duration::from_millis(150),
        "the test needs masking to outlast the deadline: {:?}",
        started.elapsed()
    );
    let err = result.unwrap_err();
    assert!(err.message.contains("deadline passed or the task was cancelled"), "{}", err.message);
}

#[test]
fn exec_keeps_the_truncation_metadata_the_host_made_for_both_streams() {
    let plain = "head -c 1025 /dev/zero | tr '\\0' 'o'";
    let masked = "{ printf abcdefgh-0123456789; head -c 1006 /dev/zero | tr '\\0' 'e'; }";
    for (out, err, allowance) in [(plain, masked, 4096), (masked, plain, 4096), (plain, masked, 1025)] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        // The behaviour of exec, not the OS sandbox: the helper only exists in `ader`'s own tests.
        config.sandbox.backend = ader_config::SandboxBackend::Off;
        config.allow.exec = vec!["sh".to_owned()];
        config.hooks.truncate_kb = 1;
        let host = ToolHost::new(
            dir.path().to_path_buf(),
            &config,
            Redactor::new(["abcdefgh-0123456789".to_owned()]),
        )
        .unwrap()
        .with_spill_budget(allowance);
        let script = format!("{out}; {err} >&2");
        let result = call(&host, "exec", json!({"cmd": "sh", "args": ["-c", script]})).unwrap();
        let files = spill_files(&host);
        let keys = ["full_output", "stderr_full_output"].iter().filter(|k| result.get(**k).is_some()).count();
        // Every file that exists is reported, with its omitted count.
        assert_eq!(files, keys, "{result}");
        for (file, omitted) in
            [("full_output", "omitted_bytes"), ("stderr_full_output", "stderr_omitted_bytes")]
        {
            assert!(result.get(omitted).is_some(), "{omitted} missing: {result}");
            let _ = file;
        }
        if allowance >= 4096 {
            assert_eq!(files, 2, "{result}");
        }
    }
}

#[test]
fn the_exec_spill_file_never_holds_a_credential_even_across_a_read_boundary() {
    const KEY: &str = "sk-exec-spill-key-0123456789";
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.sandbox.backend = ader_config::SandboxBackend::Off;
    config.allow.exec = vec!["sh".to_owned()];
    config.hooks.truncate_kb = 1;
    let host =
        ToolHost::new(dir.path().to_path_buf(), &config, Redactor::with_credentials([], [KEY.to_owned()]))
            .unwrap();
    // The key starts 10 bytes before the first 64 KiB read ends, in both streams.
    let part = format!(
        "head -c 65526 /dev/zero | tr '\\0' 'o'; printf '{KEY}'; head -c 70000 /dev/zero | tr '\\0' 'p'"
    );
    let script = format!("{part}; {{ {part}; }} >&2");
    let result = call(&host, "exec", json!({"cmd": "sh", "args": ["-c", script]})).unwrap();
    assert!(result["full_output"].is_string() && result["stderr_full_output"].is_string(), "{result}");
    let mut found = 0;
    for entry in fs::read_dir(host.spills().path().unwrap()).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(KEY) && !text.contains(&KEY[..10]), "a spill file holds the key");
        assert!(text.contains("[redacted]"));
        found += 1;
    }
    assert_eq!(found, 2);
    assert!(!result.to_string().contains(KEY));
}
