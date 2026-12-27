//! `tools.code.*` (draht-dev/ader#22) against graphs that `draht-tools kg build` wrote; see
//! `tests/fixtures/*/PROVENANCE.md`.

use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, Engine, Host, HostError, Limits, QuickJs, Store};
use ader_hooks::Redactor;
use ader_tools::{
    catalog_with_code, code_available, CodeProvider, Source, ToolCatalog, ToolHost, DEFAULT_CODE_GRAPH,
};
use serde_json::{json, Value};
use tempfile::TempDir;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A project with the fixture's sources and its graph, the graph written after every source.
fn project(fixture: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let from = Path::new(FIXTURES).join(fixture);
    for part in ["src", "test"] {
        if from.join(part).is_dir() {
            copy_dir(&from.join(part), &dir.path().join(part));
        }
    }
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::copy(from.join("graph.json"), &graph).unwrap();
    set_mtime(&graph, SystemTime::now() + Duration::from_secs(60));
    dir
}

fn set_mtime(path: &Path, when: SystemTime) {
    File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
}

fn host(dir: &Path, tweak: impl FnOnce(&mut Config)) -> Arc<ToolHost> {
    let mut config = Config::default();
    tweak(&mut config);
    let catalog = catalog_with_code(dir, &config).unwrap();
    let provider = CodeProvider::new(dir, &config)
        .unwrap()
        .with_parse_helper(env!("CARGO_BIN_EXE_ader-code-parse").into());
    let host = ToolHost::new(dir.to_path_buf(), &config, Redactor::default()).unwrap();
    let catalog = Arc::new(catalog.sanitized(&Redactor::default()).unwrap());
    Arc::new(host.with_catalog(catalog).unwrap().with_provider(Source::Code, Arc::new(provider)))
}

fn call(host: &ToolHost, function: &str, args: Value) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(function, args, &CallContext::new(Instant::now() + Duration::from_secs(60), &cancel))
}

fn script(host: &Arc<ToolHost>, dir: &Path, source: &str) -> String {
    let limits = Limits {
        memory_bytes: 256 << 20,
        time: Duration::from_secs(60),
        output_bytes: 1 << 20,
        spill_dir: dir.join(".ader/tmp"),
        spill_dir_fd: None,
        spill_bytes: 0,
        concurrent_calls: 4,
        max_reply_bytes: 32 << 20,
        max_pending_reply_bytes: 64 << 20,
        spill_mask: None,
    };
    let outcome = QuickJs.run(source, host.clone(), &limits, &mut Store::new(), &AtomicBool::new(false));
    assert!(outcome.ok, "{outcome:?}");
    outcome.output
}

fn code_of(err: &HostError) -> &str {
    assert_eq!(err.name, "CodeError", "{err:?}");
    assert!(err.fields["hint"].as_str().is_some_and(|h| !h.is_empty()), "{err:?}");
    err.fields["code"].as_str().unwrap()
}

fn statuses(result: &Value) -> Vec<(String, String)> {
    result["exports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["symbol"].as_str().unwrap().to_owned(), e["status"].as_str().unwrap().to_owned()))
        .collect()
}

fn status_of(result: &Value, symbol: &str) -> String {
    statuses(result).into_iter().find(|(s, _)| s == symbol).unwrap_or_else(|| panic!("{symbol} missing")).1
}

fn t9_answer() -> String {
    fs::read_to_string(Path::new(FIXTURES).join("t9/answer.txt")).unwrap()
}

#[test]
fn t9_is_answered_exactly_by_one_call_from_a_script() {
    let dir = project("t9");
    let host = host(dir.path(), |_| {});
    let output = script(
        &host,
        dir.path(),
        "const r = await tools.code.exports({ unreferenced: true });
         text(r.exports.filter(e => e.symbol.startsWith('src/gen/')).map(e => e.symbol).sort().join('\\n'));",
    );
    let want = t9_answer();
    assert_eq!(output.trim_end(), want.trim_end());
    assert_eq!(want.lines().count(), 36);
}

#[test]
fn t9_has_no_uncertain_or_skipped_files_and_narrows_by_directory() {
    let dir = project("t9");
    let host = host(dir.path(), |_| {});
    let all = call(&host, "code.exports", json!({ "unreferenced": true })).unwrap();
    assert_eq!(all["uncertain"], json!([]));
    assert_eq!(all["skipped"], json!([]));
    let gen = call(&host, "code.exports", json!({ "unreferenced": true, "file": "src/gen/" })).unwrap();
    let mut symbols: Vec<_> =
        gen["exports"].as_array().unwrap().iter().map(|e| e["symbol"].as_str().unwrap()).collect();
    symbols.sort();
    assert_eq!(symbols.join("\n"), t9_answer().trim_end());
}

#[test]
fn t9_references_and_importers_agree_with_the_graph() {
    let dir = project("t9");
    let host = host(dir.path(), |_| {});
    let importers = call(&host, "code.importers", json!({ "file": "src/gen/m005.ts" })).unwrap();
    let files: Vec<_> =
        importers["importers"].as_array().unwrap().iter().map(|i| i["file"].as_str().unwrap()).collect();
    for expected in ["src/gen/m006.ts", "src/gen/m007.ts", "src/gen/m009.ts", "src/gen-report.ts"] {
        assert!(files.contains(&expected), "{expected} not in {files:?}");
    }
    // An aliased import still counts, and the same name from another module does not.
    let refs = call(&host, "code.references", json!({ "symbol": "src/gen/m005.ts:foldBatch" })).unwrap();
    let from: Vec<_> =
        refs["references"].as_array().unwrap().iter().map(|r| r["file"].as_str().unwrap()).collect();
    assert!(from.contains(&"src/gen/m006.ts") && from.contains(&"src/gen/m009.ts"), "{from:?}");
    assert_eq!(refs["exported"], true);
}

#[test]
fn derived_exportedness_and_re_exports() {
    let dir = project("mix");
    let host = host(dir.path(), |_| {});
    let all = call(&host, "code.exports", json!({})).unwrap();
    // Not exported: neither declared with `export` nor listed.
    let symbols: Vec<_> = statuses(&all).into_iter().map(|(s, _)| s).collect();
    assert!(!symbols.contains(&"src/lib.ts:internal".to_owned()));
    assert!(!symbols.contains(&"src/lib.ts:bar".to_owned()), "methods are not exports");
    assert_eq!(status_of(&all, "src/lib.ts:used"), "used");
    assert_eq!(status_of(&all, "src/lib.ts:Foo"), "used");
    assert_eq!(status_of(&all, "src/lib.ts:unusedFn"), "unreferenced");
    // `export { hidden as shown }`: exported under an alias, and read inside the file: its name is spelled
    // outside its declaration, so it is not called unused (the name guard).
    assert_eq!(status_of(&all, "src/lib.ts:hidden"), "uncertain");
    let item =
        all["exports"].as_array().unwrap().iter().find(|e| e["symbol"] == "src/lib.ts:hidden").unwrap();
    assert_eq!(
        (item["reason"].as_str(), item["at"].as_str()),
        (Some("name_mentioned"), Some("src/lib.ts:7"))
    );
    // Re-exports count as use, named (also under another name) and star; a sibling that is not re-exported does not.
    assert_eq!(status_of(&all, "src/impl.ts:onlyReexported"), "used");
    assert_eq!(status_of(&all, "src/impl.ts:notBarrel"), "unreferenced");
    assert_eq!(status_of(&all, "src/impl2.ts:starred"), "used");
    let refs = call(&host, "code.references", json!({ "symbol": "src/impl.ts:onlyReexported" })).unwrap();
    assert_eq!(refs["references"], json!([{ "file": "src/named.ts", "line": 1, "kind": "re_export" }]));
}

#[test]
fn colliding_names_are_addressed_by_file() {
    let dir = project("mix");
    let host = host(dir.path(), |_| {});
    let all = call(&host, "code.exports", json!({})).unwrap();
    assert_eq!(status_of(&all, "src/lib.ts:dup"), "used");
    assert_eq!(status_of(&all, "src/other.ts:dup"), "unreferenced");
    // Overloads are one declaration under one address.
    assert_eq!(
        all["exports"].as_array().unwrap().iter().filter(|e| e["symbol"] == "src/overload.ts:ov").count(),
        1
    );
    let err = call(&host, "code.references", json!({ "symbol": "dup" })).unwrap_err();
    assert_eq!(code_of(&err), "ambiguous_symbol");
    assert!(err.fields["hint"].as_str().unwrap().contains("src/lib.ts:dup, src/other.ts:dup"), "{err:?}");
    assert!(err.message.contains("src/lib.ts:dup, src/other.ts:dup"), "{err:?}");
    let err = call(&host, "code.references", json!({ "symbol": "src/main.ts:dup" })).unwrap_err();
    assert_eq!(code_of(&err), "unknown_symbol");
    assert!(err.fields["hint"].as_str().unwrap().contains("src/lib.ts:dup"), "{err:?}");
}

#[test]
fn whole_module_imports_make_a_file_uncertain_not_unused() {
    let dir = project("mix");
    let host = host(dir.path(), |_| {});
    let all = call(&host, "code.exports", json!({ "unreferenced": true })).unwrap();
    let unused: Vec<_> = statuses(&all).into_iter().map(|(s, _)| s).collect();
    assert!(!unused.contains(&"src/nsTarget.ts:wholeModule".to_owned()), "{unused:?}");
    assert!(!unused.contains(&"src/lazy.ts:lazyFn".to_owned()), "{unused:?}");
    assert!(unused.contains(&"src/lib.ts:unusedFn".to_owned()));
    assert_eq!(
        all["uncertain"],
        json!([
            { "file": "src/lazy.ts", "reasons": ["dynamic_import"], "symbols": 1 },
            // `hidden` is read inside its file: spelled outside its declaration.
            { "file": "src/lib.ts", "reasons": ["name_mentioned"], "symbols": 1 },
            { "file": "src/nsTarget.ts", "reasons": ["namespace_import"], "symbols": 1 },
        ])
    );
    let everything = call(&host, "code.exports", json!({})).unwrap();
    assert_eq!(status_of(&everything, "src/lazy.ts:lazyFn"), "uncertain");
    let refs = call(&host, "code.references", json!({ "symbol": "src/nsTarget.ts:wholeModule" })).unwrap();
    assert_eq!(refs["uncertain"], json!([{ "file": "src/ns.ts", "reason": "namespace_import" }]));
}

#[test]
fn files_whose_exports_cannot_be_derived_are_skipped_and_named() {
    let dir = project("mix");
    let host = host(dir.path(), |_| {});
    let all = call(&host, "code.exports", json!({})).unwrap();
    assert_eq!(
        all["skipped"],
        json!([
            { "reason": "commonjs", "files": 1, "examples": ["src/legacy.js"] },
            { "reason": "language", "files": 1, "examples": ["src/util.go"] },
        ])
    );
    for file in ["src/legacy.js", "src/util.go"] {
        let err = call(&host, "code.exports", json!({ "file": file })).unwrap_err();
        assert_eq!(code_of(&err), "unsupported");
    }
}

#[test]
fn importers_name_the_statement_kind() {
    let dir = project("mix");
    let host = host(dir.path(), |_| {});
    let result = call(&host, "code.importers", json!({ "file": "src/impl.ts" })).unwrap();
    assert_eq!(result["importers"], json!([{ "file": "src/named.ts", "line": 1, "kind": "re_export" }]));
    let result = call(&host, "code.importers", json!({ "file": "./src/lazy.ts" })).unwrap();
    assert_eq!(result["importers"], json!([{ "file": "src/dyn.ts", "line": 1, "kind": "dynamic_import" }]));
    let err = call(&host, "code.importers", json!({ "file": "lazy.ts" })).unwrap_err();
    assert_eq!(code_of(&err), "unknown_file");
    assert!(err.fields["hint"].as_str().unwrap().contains("src/lazy.ts"), "{err:?}");
}

#[test]
fn a_changed_deleted_or_added_file_makes_the_graph_stale() {
    let later = SystemTime::now() + Duration::from_secs(3600);
    let changed = project("mix");
    let h = host(changed.path(), |_| {});
    assert!(call(&h, "code.exports", json!({})).is_ok());
    fs::write(changed.path().join("src/lib.ts"), "export const replacement = 1").unwrap();
    set_mtime(&changed.path().join("src/lib.ts"), later);
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
    assert!(err.message.contains("`src/lib.ts` changed"), "{err:?}");
    // A graph written after the change is fresh again.
    set_mtime(&changed.path().join(DEFAULT_CODE_GRAPH), later + Duration::from_secs(60));
    assert!(call(&h, "code.exports", json!({})).is_ok());

    let deleted = project("mix");
    let h = host(deleted.path(), |_| {});
    fs::remove_file(deleted.path().join("src/other.ts")).unwrap();
    let err = call(&h, "code.importers", json!({ "file": "src/impl.ts" })).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
    assert!(err.message.contains("`src/other.ts` is gone"), "{err:?}");

    let added = project("mix");
    let h = host(added.path(), |_| {});
    fs::write(added.path().join("src/new.ts"), "export const x = 1;\n").unwrap();
    set_mtime(&added.path().join("src/new.ts"), later);
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
    assert!(err.message.contains("`src/new.ts` was added"), "{err:?}");
}

#[test]
fn a_broken_graph_is_a_typed_error() {
    let dir = project("mix");
    let h = host(dir.path(), |_| {});
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::write(&graph, "{ \"nodes\": 3 }").unwrap();
    set_mtime(&graph, SystemTime::now() + Duration::from_secs(60));
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_invalid");
    fs::remove_file(&graph).unwrap();
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_missing");
}

#[test]
fn a_result_over_the_limit_is_an_error_never_a_cut_list() {
    let dir = project("t9");
    let h = host(dir.path(), |c| c.hooks.truncate_kb = 4);
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(err.name, "Violation");
    assert_eq!(err.fields["rule"], "hooks.truncate_kb");
    assert!(err.fields["hint"].as_str().unwrap().contains("`file`"));
    // Narrowed by file, the same call returns everything of that file.
    let part = call(&h, "code.exports", json!({ "file": "src/gen/m005.ts" })).unwrap();
    assert!(!part["exports"].as_array().unwrap().is_empty());
    assert!(part.get("truncated").is_none());
    // The error is audited like any refused call.
    let audit = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(audit.contains("\"function\":\"code.exports\""), "{audit}");
}

#[test]
fn arguments_are_checked() {
    let dir = project("mix");
    let h = host(dir.path(), |_| {});
    for (function, args) in [
        ("code.exports", json!({ "unreferenced": "yes" })),
        ("code.exports", json!({ "other": 1 })),
        ("code.references", json!({})),
        ("code.importers", json!({ "file": 3 })),
    ] {
        let err = call(&h, function, args).unwrap_err();
        assert!(err.message.contains("Expected {"), "{err:?}");
    }
}

#[test]
fn the_catalog_has_code_only_when_a_graph_exists() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::default();
    assert!(!code_available(dir.path(), &config));
    let without = catalog_with_code(dir.path(), &config).unwrap();
    assert_eq!(without.ids(), ToolCatalog::builtin().ids());
    let with = project("mix");
    let catalog = catalog_with_code(with.path(), &config).unwrap();
    let ids = catalog.ids();
    assert!(["code.exports", "code.importers", "code.references"]
        .iter()
        .all(|id| ids.contains(&(*id).to_owned())));
    assert!(catalog.entries().iter().filter(|e| e.namespace == ["code"]).all(|e| e.source == Source::Code));
}

#[test]
fn a_configured_graph_path_is_used() {
    let dir = project("mix");
    let moved = dir.path().join("graphs/code.json");
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    fs::rename(dir.path().join(DEFAULT_CODE_GRAPH), &moved).unwrap();
    let mut config = Config::default();
    assert!(!code_available(dir.path(), &config));
    config.code.graph = Some("graphs/code.json".into());
    assert!(code_available(dir.path(), &config));
    let h = host(dir.path(), |c| c.code.graph = Some("graphs/code.json".into()));
    assert!(call(&h, "code.exports", json!({ "file": "src/lib.ts" })).is_ok());
}
