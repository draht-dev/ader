//! Second review round of `tools.code.*` (draht-dev/ader#22): each reproduction against a graph that
//! `draht-tools kg build` wrote; see `tests/fixtures/r2/PROVENANCE.md`. The deep-nesting case that used to
//! abort the process is in `code_deep.rs`, a binary of its own.

use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::{catalog_with_code, CodeProvider, Source, ToolHost, DEFAULT_CODE_GRAPH};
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

fn later(seconds: u64) -> SystemTime {
    SystemTime::now() + Duration::from_secs(seconds)
}

fn long_ago() -> SystemTime {
    SystemTime::now() - Duration::from_secs(86_400)
}

fn set_mtime(path: &Path, when: SystemTime) {
    File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
}

/// The project as it is when a graph has just been built in a project of ader: `.ader` is there, and nothing is
/// newer than the graph.
fn settle(dir: &TempDir) {
    fs::create_dir_all(dir.path().join(".ader")).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    set_mtime(&dir.path().join(DEFAULT_CODE_GRAPH), SystemTime::now());
    std::thread::sleep(Duration::from_millis(60));
}

/// The fixture `r2/<name>`: its sources, and its graph written after every source.
fn project(name: &str) -> TempDir {
    project_in("r2", name)
}

fn project_in(round: &str, name: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let from = Path::new(FIXTURES).join(round).join(name);
    for entry in fs::read_dir(&from).unwrap() {
        let entry = entry.unwrap();
        let file = entry.file_name();
        if file == "graph.json" || file == "PROVENANCE.md" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dir.path().join(&file));
        } else {
            fs::copy(entry.path(), dir.path().join(&file)).unwrap();
        }
    }
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::copy(from.join("graph.json"), &graph).unwrap();
    set_mtime(&graph, later(60));
    dir
}

/// The project of the `review` fixture of round one.
fn review_project() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let from = Path::new(FIXTURES).join("review");
    for entry in fs::read_dir(&from).unwrap() {
        let entry = entry.unwrap();
        let file = entry.file_name();
        if file == "graph.json" || file == "PROVENANCE.md" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dir.path().join(&file));
        }
    }
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::copy(from.join("graph.json"), &graph).unwrap();
    set_mtime(&graph, later(60));
    dir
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

fn code_of(err: &HostError) -> &str {
    assert_eq!(err.name, "CodeError", "{err:?}");
    err.fields["code"].as_str().unwrap()
}

fn status_of(result: &Value, symbol: &str) -> String {
    result["exports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["symbol"] == symbol)
        .unwrap_or_else(|| panic!("{symbol} is not listed in {result}"))["status"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn symbols(result: &Value) -> Vec<String> {
    let mut found: Vec<String> = result["exports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["symbol"].as_str().unwrap().to_owned())
        .collect();
    found.sort();
    found
}

fn refs(result: &Value) -> Vec<(String, u64, String)> {
    result["references"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["file"].as_str().unwrap().to_owned(),
                r["line"].as_u64().unwrap(),
                r["kind"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn reference(file: &str, line: u64, kind: &str) -> (String, u64, String) {
    (file.to_owned(), line, kind.to_owned())
}

fn exports(h: &ToolHost, file: &str) -> Value {
    call(h, "code.exports", json!({ "file": file })).unwrap()
}

fn references(h: &ToolHost, symbol: &str) -> Value {
    call(h, "code.references", json!({ "symbol": symbol })).unwrap()
}

fn coverage_reasons(result: &Value) -> Vec<String> {
    result["coverage"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].as_str().unwrap().to_owned())
        .collect()
}

fn assert_complete(result: &Value) {
    assert_eq!(result["coverage"], json!({ "complete": true }), "{result}");
}

// Finding 1: restricted reads must not turn used exports into unused ones.

#[test]
fn r01_a_partial_view_never_answers_unused() {
    let dir = review_project();
    let h = host(dir.path(), |c| c.allow.read = vec!["public".into(), ".planning/codebase".into()]);
    // `internal/hidden.ts` calls `public/ok.ts:ok`, and the caller may not read it.
    let one = exports(&h, "public/ok.ts");
    assert_eq!(status_of(&one, "public/ok.ts:ok"), "uncertain", "{one}");
    assert_eq!(one["coverage"]["complete"], false);
    assert!(coverage_reasons(&one).contains(&"unreadable_files".to_owned()), "{one}");
    let only_unused =
        call(&h, "code.exports", json!({ "file": "public/ok.ts", "unreferenced": true })).unwrap();
    assert_eq!(only_unused["exports"], json!([]), "{only_unused}");
    let refs = references(&h, "public/ok.ts:ok");
    assert_eq!(refs["coverage"]["complete"], false, "{refs}");
    // Nothing names a path the caller cannot read.
    for result in [&one, &only_unused, &refs] {
        assert!(!result.to_string().contains("internal"), "{result}");
    }
    // The same project, read whole, has complete coverage.
    let whole = host(dir.path(), |_| {});
    assert_eq!(status_of(&exports(&whole, "public/ok.ts"), "public/ok.ts:ok"), "used");
}

// Finding 3: parsed named imports count when the graph has no symbol edge.

#[test]
fn r03_parsed_named_imports_supplement_the_graph() {
    let dir = project("f3");
    let h = host(dir.path(), |_| {});
    let all = exports(&h, "lib.ts");
    for symbol in ["lib.ts:foo", "lib.ts:bar", "lib.ts:inner"] {
        assert_eq!(status_of(&all, symbol), "used", "{symbol} in {all}");
    }
    assert_eq!(status_of(&all, "lib.ts:baz"), "unreferenced");
    assert_complete(&all);
    assert_eq!(refs(&references(&h, "lib.ts:foo")), [reference("use1.ts", 1, "import")]);
    assert_eq!(refs(&references(&h, "lib.ts:bar")), [reference("use2.ts", 1, "import")]);
    assert_eq!(refs(&references(&h, "lib.ts:inner")), [reference("use3.ts", 1, "import")]);
}

// Finding 4: a specifier resolves to one file, in Node and TypeScript order.

#[test]
fn r04_a_directory_specifier_reaches_the_index_file() {
    let dir = project("f4a");
    let h = host(dir.path(), |_| {});
    assert_eq!(status_of(&exports(&h, "index.ts"), "index.ts:make"), "used");
    assert_eq!(refs(&references(&h, "index.ts:make")), [reference("use.ts", 1, "import")]);
}

#[test]
fn r04_a_namespace_import_of_a_directory_makes_the_index_uncertain() {
    let dir = project("f4b");
    let h = host(dir.path(), |_| {});
    let result = exports(&h, "index.ts");
    assert_eq!(status_of(&result, "index.ts:foo"), "uncertain", "{result}");
    assert_eq!(result["uncertain"][0]["reasons"], json!(["namespace_import"]));
}

#[test]
fn r04_a_file_beats_a_directory_and_an_exact_name_is_not_stripped() {
    let dir = project("f4c");
    let h = host(dir.path(), |_| {});
    let all = call(&h, "code.exports", json!({})).unwrap();
    assert_eq!(status_of(&all, "lib.ts:makeA"), "used");
    assert_eq!(status_of(&all, "lib/index.ts:makeB"), "unreferenced", "{all}");
    assert_eq!(refs(&references(&h, "lib.ts:makeA")), [reference("use.ts", 1, "import")]);
    assert_eq!(references(&h, "lib/index.ts:makeB")["references"], json!([]));
}

#[test]
fn r04_a_json_module_is_not_the_typescript_file() {
    let dir = project("f4d");
    let h = host(dir.path(), |_| {});
    assert_eq!(status_of(&exports(&h, "lib.ts"), "lib.ts:makeT"), "unreferenced");
    assert_eq!(references(&h, "lib.ts:makeT")["references"], json!([]));
}

// Finding 5: literal dynamic imports and requires with a second argument or a trailing comma.

#[test]
fn r05_dynamic_import_and_require_variants_make_the_module_uncertain() {
    for (name, user, reason) in [
        ("f5/a", "use.ts", "dynamic_import"),
        ("f5/b", "use.ts", "dynamic_import"),
        ("f5/c", "use.js", "namespace_import"),
    ] {
        let dir = project(name);
        let h = host(dir.path(), |_| {});
        let result = exports(&h, "lib.ts");
        assert_eq!(status_of(&result, "lib.ts:foo"), "uncertain", "{name}: {result}");
        assert_eq!(result["uncertain"][0]["reasons"], json!([reason]), "{name}");
        // `use.ts:lazy`, a declaration kg left out, is listed too; the question is about `lib.ts`.
        let unused = call(&h, "code.exports", json!({ "unreferenced": true, "file": "lib.ts" })).unwrap();
        assert_eq!(unused["exports"], json!([]), "{name}");
        let refs = references(&h, "lib.ts:foo");
        assert_eq!(refs["uncertain"], json!([{ "file": user, "reason": reason }]), "{name}");
    }
}

// Finding 6: JSX text and regular expressions do not desynchronise the reader.

#[test]
fn r06_an_apostrophe_in_jsx_text_does_not_hide_the_next_import() {
    for (name, user) in [("f6/jsx", "page.jsx"), ("f6/tsx", "page.tsx")] {
        let dir = project(name);
        let h = host(dir.path(), |_| {});
        assert_eq!(status_of(&exports(&h, "lib.ts"), "lib.ts:chosenLib"), "used", "{name}");
        assert_eq!(refs(&references(&h, "lib.ts:chosenLib")), [reference(user, 2, "import")], "{name}");
    }
}

#[test]
fn r06_a_regex_with_quotes_does_not_hide_the_next_statement() {
    for name in ["f6/rx", "f6/rxt"] {
        let dir = project(name);
        let h = host(dir.path(), |_| {});
        assert_eq!(status_of(&exports(&h, "lib.ts"), "lib.ts:foo"), "used", "{name}");
        assert_eq!(refs(&references(&h, "lib.ts:foo")), [reference("use.ts", 2, "re_export")], "{name}");
    }
}

#[test]
fn r06_jsx_text_that_looks_like_a_statement_is_not_one() {
    let dir = project("f6/text");
    let h = host(dir.path(), |_| {});
    assert_eq!(status_of(&exports(&h, "lib.ts"), "lib.ts:foo"), "unreferenced");
    assert_eq!(references(&h, "lib.ts:foo")["references"], json!([]));
}

// Finding 7: membership and resolution inputs, not only mtimes.

fn git(dir: &Path, args: &[&str]) {
    assert!(Command::new("git").args(args).current_dir(dir).status().unwrap().success(), "git {args:?}");
}

#[test]
fn r07_a_removed_ignore_rule_makes_the_graph_stale() {
    let dir = project("f7a");
    git(dir.path(), &["init", "-q"]);
    let h = host(dir.path(), |_| {});
    let before = call(&h, "code.exports", json!({ "unreferenced": true })).unwrap();
    assert_complete(&before);
    fs::remove_file(dir.path().join(".gitignore")).unwrap();
    let err = call(&h, "code.exports", json!({ "unreferenced": true })).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale", "{err:?}");
    // Also for a process that starts after the change: the file that kg skipped is there, older than the graph.
    let fresh = host(dir.path(), |_| {});
    let err = call(&fresh, "code.exports", json!({ "unreferenced": true })).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale", "{err:?}");
}

#[test]
fn r07_a_copied_importer_with_an_old_mtime_makes_the_graph_stale() {
    let use_ts = "import { foo } from \"./lib\"\nexport const got = foo\n";
    let dir = project("f7b");
    let h = host(dir.path(), |_| {});
    assert_complete(&call(&h, "code.exports", json!({})).unwrap());
    let path = dir.path().join("use.ts");
    fs::write(&path, use_ts).unwrap();
    set_mtime(&path, long_ago());
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale", "{err:?}");
    assert!(!err.message.contains("Err"), "{err:?}");
    let again = project("f7b");
    fs::write(again.path().join("use.ts"), use_ts).unwrap();
    set_mtime(&again.path().join("use.ts"), long_ago());
    let err = call(&host(again.path(), |_| {}), "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale", "{err:?}");
}

#[test]
fn r07_a_changed_manifest_is_read_regardless_of_its_timestamp() {
    let manifest = "{ \"name\": \"localpkg\", \"exports\": \"./b.ts\" }\n";
    // Newer than the graph.
    let dir = project("f7c");
    let h = host(dir.path(), |_| {});
    assert!(call(&h, "code.exports", json!({ "file": "b.ts" })).is_ok());
    fs::write(dir.path().join("package.json"), manifest).unwrap();
    set_mtime(&dir.path().join("package.json"), later(3600));
    assert_eq!(status_of(&exports(&h, "b.ts"), "b.ts:foo"), "uncertain");
    // Changed after the graph was read, with its old mtime put back.
    let dir = project("f7c");
    settle(&dir);
    let h = host(dir.path(), |_| {});
    assert!(call(&h, "code.exports", json!({ "file": "b.ts" })).is_ok());
    let path = dir.path().join("package.json");
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, manifest).unwrap();
    set_mtime(&path, before);
    assert_eq!(status_of(&exports(&h, "b.ts"), "b.ts:foo"), "uncertain");
    // A manifest of the same size and time but other bytes counts too.
    let dir = project("f7c");
    settle(&dir);
    let h = host(dir.path(), |_| {});
    assert!(call(&h, "code.exports", json!({ "file": "b.ts" })).is_ok());
    let path = dir.path().join("package.json");
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    let original = fs::read_to_string(&path).unwrap();
    fs::write(&path, original.replace("a.ts", "b.ts")).unwrap();
    set_mtime(&path, before);
    assert_eq!(status_of(&exports(&h, "b.ts"), "b.ts:foo"), "uncertain");
}

// Finding 8: readable files the graph lacks.

#[test]
fn r08_a_file_kg_left_out_for_its_size_is_disclosed() {
    let dir = project("f8a");
    let head = "import { foo } from \"./lib\"\nexport const x = foo\n// ";
    let body = "x".repeat(2_000_054 - head.len() - 1);
    fs::write(dir.path().join("use.ts"), format!("{head}{body}\n")).unwrap();
    let h = host(dir.path(), |_| {});
    let result = exports(&h, "lib.ts");
    assert_eq!(status_of(&result, "lib.ts:foo"), "uncertain", "{result}");
    assert_eq!(result["coverage"]["complete"], false);
    assert_eq!(coverage_reasons(&result), ["unindexed_files"]);
    assert!(!result.to_string().contains("use.ts"), "{result}");
    let unused = call(&h, "code.exports", json!({ "unreferenced": true })).unwrap();
    assert_eq!(unused["exports"], json!([]));
}

#[test]
fn r08_a_file_whose_node_id_collides_is_read_all_the_same() {
    let dir = project("f8b");
    let h = host(dir.path(), |_| {});
    // The second file has a declaration and an edge in the graph, but no file node.
    assert_eq!(symbols(&exports(&h, "foo_bar.ts")), ["foo_bar.ts:got"]);
    assert_eq!(references(&h, "foo_bar.ts:got")["line"], 2);
    assert_eq!(call(&h, "code.importers", json!({"file":"foo_bar.ts"})).unwrap()["importers"], json!([]));
    let result = exports(&h, "other.ts");
    assert_eq!(status_of(&result, "other.ts:make"), "used", "{result}");
    assert_complete(&result);
}

/// `const worker` in `bench.ts` has the id of the file `bench.worker.ts`, and a call of a CommonJS module ends at
/// its file: both are normal code, and kg writes edges for them that no symbol or file fits.
#[test]
fn a_symbol_with_the_id_of_a_file_hides_neither_the_file_nor_the_graph() {
    let dir = project("one-id");
    settle(&dir);
    let h = host(dir.path(), |_| {});
    let result = call(&h, "code.exports", json!({})).unwrap();
    assert_complete(&result);
    // Only the file that the graph lacks imports `work`.
    assert_eq!(status_of(&result, "lib.ts:work"), "used", "{result}");
    assert_eq!(status_of(&result, "lib.ts:run"), "used", "{result}");
    assert_eq!(status_of(&result, "lib.ts:idle"), "unreferenced", "{result}");
    let importers = call(&h, "code.importers", json!({ "file": "lib.ts" })).unwrap();
    let files: Vec<_> = importers["importers"].as_array().unwrap().iter().map(|i| &i["file"]).collect();
    assert_eq!(files, ["bench.ts", "bench.worker.ts"], "{importers}");
    // It is held to the time of the graph like the others.
    let worker = dir.path().join("bench.worker.ts");
    let text = fs::read_to_string(&worker).unwrap();
    fs::write(&worker, "export {}\n").unwrap();
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale", "{err:?}");
    fs::write(&worker, text).unwrap();
    assert_eq!(call(&h, "code.exports", json!({})).unwrap(), result);
}

// Finding 9: exports belong to declared names, not to lines.

#[test]
fn r09_a_name_on_the_line_of_an_exported_declaration_is_not_exported() {
    let dir = project("f9");
    let h = host(dir.path(), |_| {});
    let a = references(&h, "a.ts:priv");
    assert_eq!(a["exported"], false, "{a}");
    assert_eq!(a["references"], json!([]), "`export *` of a.ts does not re-export priv: {a}");
    let c = references(&h, "c.ts:priv2");
    assert_eq!(c["exported"], false, "{c}");
    assert_eq!(c["references"], json!([]), "the default import is not priv2's: {c}");
    let e = exports(&h, "e.ts");
    assert_eq!(symbols(&e), ["e.ts:outer"], "a nested function is not an export: {e}");
    assert_eq!(references(&h, "e.ts:innerOne")["exported"], false);
}

// Finding 10: reference traversal.

#[test]
fn r10_a_default_travels_through_barrels() {
    let dir = project("f10/a");
    let h = host(dir.path(), |_| {});
    assert_eq!(status_of(&exports(&h, "lib.ts"), "lib.ts:make"), "used");
    let result = references(&h, "lib.ts:make");
    assert_eq!(
        refs(&result),
        [
            reference("b1.ts", 1, "re_export"),
            reference("b2.ts", 1, "re_export"),
            reference("final.ts", 1, "import")
        ]
    );
    let dir = project("f10/b");
    let h = host(dir.path(), |_| {});
    let result = references(&h, "lib.ts:foo");
    assert_eq!(refs(&result), [reference("b1.ts", 1, "re_export"), reference("final.ts", 1, "import")]);
}

#[test]
fn r10_every_import_statement_of_a_symbol_counts() {
    let dir = project("f10/c");
    let h = host(dir.path(), |_| {});
    let result = references(&h, "lib.ts:foo");
    assert_eq!(refs(&result), [reference("use.ts", 1, "import"), reference("use.ts", 2, "import")]);
}

#[test]
fn r10_an_explicit_re_export_shadows_export_star() {
    let dir = project("f10/d");
    let h = host(dir.path(), |_| {});
    assert_eq!(references(&h, "lib.ts:foo")["references"], json!([]));
    let alt = references(&h, "alt.ts:foo");
    assert_eq!(refs(&alt), [reference("barrel.ts", 2, "re_export"), reference("third.ts", 1, "re_export")]);
    // The shadowed export is not called unused on the strength of a name that is spelled elsewhere.
    let all = exports(&h, "lib.ts");
    assert_eq!(status_of(&all, "lib.ts:foo"), "uncertain");
    let item = &all["exports"][0];
    assert_eq!(
        (item["reason"].as_str(), item["at"].as_str()),
        (Some("name_mentioned"), Some("barrel.ts:2")),
        "{item}"
    );
}

// Finding 11

#[test]
fn r11_a_package_import_stays_in_doubt_next_to_a_relative_one() {
    let dir = project("f11");
    let h = host(dir.path(), |_| {});
    let result = exports(&h, "lib.ts");
    assert_eq!(status_of(&result, "lib.ts:make"), "uncertain", "{result}");
    assert_eq!(result["uncertain"][0]["reasons"], json!(["unresolved_import"]), "{result}");
    let refs = references(&h, "lib.ts:make");
    assert_eq!(refs["uncertain"], json!([{ "file": "use.ts", "reason": "unresolved_import" }]));
}

// Finding 12: what a broken graph says, and what counts as a broken graph.

fn edited(edit: impl FnOnce(&mut Value)) -> TempDir {
    let dir = review_project();
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    let mut value: Value = serde_json::from_slice(&fs::read(&graph).unwrap()).unwrap();
    edit(&mut value);
    fs::write(&graph, serde_json::to_vec(&value).unwrap()).unwrap();
    set_mtime(&graph, later(60));
    dir
}

fn restricted(dir: &Path) -> Arc<ToolHost> {
    host(dir, |c| c.allow.read = vec!["public".into(), ".planning/codebase".into()])
}

fn denied_ids(graph: &Value) -> Vec<String> {
    graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["source_file"].as_str().is_some_and(|f| f.starts_with("internal/")))
        .map(|n| n["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn r12_diagnostics_do_not_name_denied_nodes() {
    let denied = {
        let dir = review_project();
        let graph: Value =
            serde_json::from_slice(&fs::read(dir.path().join(DEFAULT_CODE_GRAPH)).unwrap()).unwrap();
        denied_ids(&graph)
    };
    assert!(denied.len() > 2);
    let duplicate = edited(|g| {
        let node =
            g["nodes"].as_array().unwrap().iter().find(|n| n["id"] == denied[1].as_str()).unwrap().clone();
        g["nodes"].as_array_mut().unwrap().push(node);
    });
    let dangling = edited(|g| {
        let edges = g["edges"].as_array_mut().unwrap();
        edges.push(json!({
            "source": denied[0], "target": "no_such_node", "relation": "imports_from",
            "source_file": "internal/hidden.ts", "source_location": "L1"
        }));
    });
    for dir in [&duplicate, &dangling] {
        let err = call(&restricted(dir.path()), "code.exports", json!({})).unwrap_err();
        assert_eq!(code_of(&err), "graph_invalid", "{err:?}");
        let text = format!("{err:?}");
        assert!(!text.contains("internal") && denied.iter().all(|id| !text.contains(id.as_str())), "{text}");
    }
}

#[test]
fn r12_an_edge_between_the_wrong_kinds_of_node_changes_no_answer() {
    // Add edges at lines no actual statement could duplicate. The two targets have distinct ids
    // and neither id is shared. Check the answers that list edges, even when no status changes.
    let wrong = edited(|g| {
        let edges = g["edges"].as_array_mut().unwrap();
        for (relation, target) in [("imports", "f10_a"), ("imports_from", "f10_a_twin")] {
            edges.push(json!({
                "source":"f7_caller","target":target,"relation":relation,
                "source_file":"f7/caller.ts","source_location":"L40"
            }));
        }
    });
    let original = review_project();
    let before = host(original.path(), |_| {});
    let after = host(wrong.path(), |_| {});
    for (tool, args) in [
        ("code.exports", json!({})),
        ("code.references", json!({"symbol":"f10/a.js:twin"})),
        ("code.importers", json!({"file":"f10/a.js"})),
    ] {
        assert_eq!(call(&after, tool, args.clone()).unwrap(), call(&before, tool, args).unwrap());
    }
}

#[test]
fn r12_a_definition_without_a_source_file_is_invalid() {
    let dir = edited(|g| {
        let defined = g["edges"].as_array().unwrap().iter().find(|e| e["relation"] == "defines").unwrap()
            ["target"]
            .clone();
        let node = g["nodes"].as_array_mut().unwrap().iter_mut().find(|n| n["id"] == defined).unwrap();
        node.as_object_mut().unwrap().remove("source_file");
    });
    let err = call(&host(dir.path(), |_| {}), "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_invalid", "{err:?}");
}

// Non-blocking: CommonJS

#[test]
fn commonjs_files_do_not_claim_to_have_no_exports() {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&Path::new(FIXTURES).join("mix/src"), &dir.path().join("src"));
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::copy(Path::new(FIXTURES).join("mix/graph.json"), &graph).unwrap();
    set_mtime(&graph, later(60));
    let h = host(dir.path(), |_| {});
    let result = references(&h, "src/legacy.js:old");
    assert!(result.get("exported").is_none(), "{result}");
}

// The name guard: a reader that is wrong cannot make an export `unused`.

#[test]
fn b_a_statement_kg_misses_is_read_by_the_parser() {
    // After a regular expression that follows `)` an import is a statement like any other; kg misses
    // `import{foo}from"./lib"`, and a lexer that took the regular expression for a division missed it too.
    let dir = project("guard");
    let h = host(dir.path(), |_| {});
    let result = exports(&h, "lib.ts");
    assert_complete(&result);
    assert_eq!(status_of(&result, "lib.ts:foo"), "used", "{result}");
    assert_eq!(status_of(&result, "lib.ts:other"), "unreferenced", "a name spelled nowhere is still unused");
    let only_unused = call(&h, "code.exports", json!({ "unreferenced": true })).unwrap();
    assert_eq!(symbols(&only_unused), ["lib.ts:other", "use.js:x"]);
}

// Round 3: the verdict is evidence, and the bugs that were left.

#[test]
fn r3_the_old_name_of_the_filter_is_not_accepted() {
    let dir = project("f3");
    let h = host(dir.path(), |_| {});
    let err = call(&h, "code.exports", json!({ "unused": true })).unwrap_err();
    assert!(err.message.contains("unused"), "{err:?}");
    assert!(call(&h, "code.exports", json!({ "unreferenced": true })).is_ok());
}

#[test]
fn r3_the_description_says_what_a_call_answers_and_then_that_it_is_evidence() {
    let dir = project("f3");
    let h = host(dir.path(), |_| {});
    let catalog = h.catalog();
    let text = catalog.declarations(usize::MAX);
    // Models skipped the functions while the gaps came first (draht-dev/ader#22).
    let (answer, evidence) = (text.find("One call covers"), text.find("evidence, not proof"));
    assert!(answer.is_some() && answer < evidence, "{text}");
    for needle in ["before you delete", "fs.read", "`calls`", "repeated_calls"] {
        assert!(text.contains(needle), "{needle} is not in the declarations");
    }
    assert!(!text.contains("unused"), "{text}");
    let api = catalog.api(&[json!("code")]).unwrap();
    for gap in ["alias", "symlink", "exports", "Vue", "JSDoc", "Git ignores", "allow.read"] {
        assert!(
            api.split("declare").next().unwrap().contains(gap),
            "{gap} is not in the instructions: {api}"
        );
    }
}

/// Adds the path of every field of `value` that `schema` does not declare.
fn undeclared(value: &Value, schema: &Value, at: &str, found: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                let at = format!("{at}.{name}");
                match schema["properties"].get(name) {
                    Some(schema) => undeclared(value, schema, &at, found),
                    None => found.push(at),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                undeclared(item, &schema["items"], &format!("{at}[]"), found);
            }
        }
        _ => {}
    }
}

#[test]
fn r3_the_signature_declares_every_field_of_an_incomplete_answer() {
    let dir = review_project();
    let h = restricted(dir.path());
    let file = "public/ok.ts";
    for (function, args) in [
        ("code.exports", json!({ "file": file })),
        ("code.references", json!({ "symbol": format!("{file}:ok") })),
        ("code.importers", json!({ "file": file })),
    ] {
        let answer = call(&h, function, args).unwrap();
        assert!(!coverage_reasons(&answer).is_empty(), "{function}: {answer}");
        let schema = h.catalog().get(function).unwrap().output_schema.clone().unwrap();
        let mut found = Vec::new();
        undeclared(&answer, &schema, function, &mut found);
        assert!(found.is_empty(), "not in the signature: {found:?}");
    }
}

#[test]
fn r3_denied_files_in_the_graph_count_against_coverage() {
    let dir = review_project();
    // The denied importer is in the graph but no longer on disk, so a walk of the project does not see it.
    fs::remove_dir_all(dir.path().join("internal")).unwrap();
    let h = restricted(dir.path());
    let result = exports(&h, "public/ok.ts");
    assert_eq!(result["coverage"]["complete"], false, "{result}");
    assert!(coverage_reasons(&result).contains(&"unreadable_files".to_owned()), "{result}");
    assert_eq!(status_of(&result, "public/ok.ts:ok"), "uncertain", "{result}");
    assert!(!result.to_string().contains("internal"), "{result}");
}

#[test]
fn r3_a_manifest_changed_before_the_first_call_is_read_with_its_old_mtime() {
    let dir = project("f7c");
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    set_mtime(&graph, SystemTime::now());
    std::thread::sleep(Duration::from_millis(60));
    let path = dir.path().join("package.json");
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, "{ \"name\": \"localpkg\", \"exports\": \"./b.ts\" }\n").unwrap();
    set_mtime(&path, before);
    let h = host(dir.path(), |_| {});
    assert_eq!(status_of(&exports(&h, "b.ts"), "b.ts:foo"), "uncertain");
}

#[test]
fn r3_every_binding_of_one_export_statement_is_listed() {
    let dir = project_in("r3", "e");
    let h = host(dir.path(), |_| {});
    let all = exports(&h, "lib.ts");
    assert_complete(&all);
    assert_eq!(symbols(&all), ["lib.ts:a", "lib.ts:b", "lib.ts:p", "lib.ts:q"], "{all}");
    assert_eq!(status_of(&all, "lib.ts:a"), "unreferenced");
    assert_eq!(status_of(&all, "lib.ts:b"), "used");
    assert_eq!(status_of(&all, "lib.ts:p"), "unreferenced");
    assert_eq!(status_of(&all, "lib.ts:q"), "used");
    let b = references(&h, "lib.ts:b");
    assert_eq!(b["exported"], true, "{b}");
    assert_eq!(refs(&b), [reference("use.ts", 1, "import")]);
}

#[test]
fn r3_dynamic_commonjs_export_shapes_are_skipped_not_listed() {
    let dir = project_in("r3", "f");
    let h = host(dir.path(), |_| {});
    let all = call(&h, "code.exports", json!({})).unwrap();
    assert_eq!(all["exports"], json!([]), "{all}");
    assert_eq!(all["skipped"][0]["reason"], "commonjs", "{all}");
    assert_eq!(all["skipped"][0]["files"], 4, "{all}");
    for symbol in ["lib.js:foo", "lib3.js:e"] {
        let result = references(&h, symbol);
        assert!(result.get("exported").is_none(), "{symbol}: {result}");
    }
}

#[test]
fn r3_importers_include_what_only_the_sources_show() {
    // kg has no edge for `import{foo}from"./lib"`; `exports` finds the import in the source, so must `importers`.
    let dir = project("f3");
    let h = host(dir.path(), |_| {});
    let result = call(&h, "code.importers", json!({ "file": "lib.ts" })).unwrap();
    let files: Vec<&str> =
        result["importers"].as_array().unwrap().iter().map(|i| i["file"].as_str().unwrap()).collect();
    for file in ["use1.ts", "use2.ts", "use3.ts"] {
        assert!(files.contains(&file), "{file} is not in {result}");
    }
    let mut seen: Vec<(&str, u64)> = result["importers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["file"].as_str().unwrap(), i["line"].as_u64().unwrap()))
        .collect();
    let all = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(all, seen.len(), "an importer is listed twice: {result}");
}

// Round 4: where the source shows what the graph may have missed, the doubt is disclosed.

fn kind_of(result: &Value, symbol: &str) -> String {
    result["exports"].as_array().unwrap().iter().find(|e| e["symbol"] == symbol).unwrap()["kind"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn r4_destructuring_gives_the_bound_names_with_renames() {
    let dir = project_in("r4", "pat");
    let h = host(dir.path(), |_| {});
    let all = exports(&h, "lib.ts");
    assert_eq!(
        symbols(&all),
        ["lib.ts:actual", "lib.ts:first", "lib.ts:p", "lib.ts:q", "lib.ts:third"],
        "the private `x` is not exported, and the renamed binding is: {all}"
    );
    assert_eq!(status_of(&all, "lib.ts:actual"), "used");
    assert_eq!(status_of(&all, "lib.ts:p"), "unreferenced");
    assert_eq!(refs(&references(&h, "lib.ts:actual")), [reference("use.ts", 1, "import")]);
    assert_eq!(references(&h, "lib.ts:x")["exported"], false);
}

#[test]
fn r4_a_generic_in_a_declarator_does_not_invent_an_export() {
    let dir = project_in("r4", "gen");
    let h = host(dir.path(), |_| {});
    let all = exports(&h, "lib.ts");
    assert_eq!(symbols(&all), ["lib.ts:items", "lib.ts:other"], "no export `number` is invented: {all}");
    // The parser tells a generic from a comparison, so nothing of the file is in doubt.
    for symbol in ["lib.ts:items", "lib.ts:other"] {
        assert_eq!(status_of(&all, symbol), "unreferenced", "{all}");
    }
    assert_eq!(all["uncertain"], json!([]), "{all}");
}

#[test]
fn r4_an_export_clause_lists_every_name_with_its_real_kind() {
    let dir = project_in("r4", "clause");
    let h = host(dir.path(), |_| {});
    let all = exports(&h, "lib.ts");
    assert_eq!(symbols(&all), ["lib.ts:a", "lib.ts:b"], "{all}");
    assert_eq!(status_of(&all, "lib.ts:b"), "used");
    assert_eq!(status_of(&all, "lib.ts:a"), "unreferenced");
    assert_eq!(kind_of(&all, "lib.ts:a"), "const");
    assert_eq!(kind_of(&all, "lib.ts:b"), "const");
    assert_eq!(references(&h, "lib.ts:b")["kind"], "const");
}

#[test]
fn r4_a_source_changed_with_its_old_mtime_is_stale_on_the_first_call() {
    let dir = project_in("r4", "mtime");
    set_mtime(&dir.path().join(DEFAULT_CODE_GRAPH), SystemTime::now());
    std::thread::sleep(Duration::from_millis(60));
    let path = dir.path().join("use.ts");
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("foo", "fo0")).unwrap();
    set_mtime(&path, before);
    let err = call(&host(dir.path(), |_| {}), "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale", "{err:?}");
}

#[test]
fn r4_a_manifest_deleted_before_the_first_call_leaves_the_graph_reference() {
    let dir = project("f7c");
    settle(&dir);
    fs::remove_file(dir.path().join("package.json")).unwrap();
    assert_eq!(status_of(&exports(&host(dir.path(), |_| {}), "a.ts"), "a.ts:foo"), "used");
}

#[test]
fn r4_a_metadata_only_change_is_not_stale_and_one_rebuild_restores_service() {
    use std::os::unix::fs::PermissionsExt;
    let chmod = |path: &Path| {
        let mut mode = fs::metadata(path).unwrap().permissions();
        mode.set_mode(mode.mode() | 0o100);
        fs::set_permissions(path, mode).unwrap();
    };
    let dir = project("f7c");
    settle(&dir);
    // A visit while the project is as the graph saw it.
    assert!(call(&host(dir.path(), |_| {}), "code.exports", json!({ "file": "b.ts" })).is_ok());
    // A source whose mode changed is the file the visit read: kg leaves a graph whose content is unchanged alone.
    chmod(&dir.path().join("use.ts"));
    assert!(call(&host(dir.path(), |_| {}), "code.exports", json!({ "file": "b.ts" })).is_ok());
    // A manifest is read even if the old mtime is put back.
    let manifest = dir.path().join("package.json");
    let before = fs::metadata(&manifest).unwrap().modified().unwrap();
    fs::write(&manifest, "{ \"name\": \"localpkg\", \"exports\": \"./b.ts\" }\n").unwrap();
    set_mtime(&manifest, before);
    assert_eq!(status_of(&exports(&host(dir.path(), |_| {}), "b.ts"), "b.ts:foo"), "uncertain");
    // A mode change alone preserves the package name.
    let other = project("f7c");
    settle(&other);
    chmod(&other.path().join("package.json"));
    assert_eq!(status_of(&exports(&host(other.path(), |_| {}), "b.ts"), "b.ts:foo"), "uncertain");
    // No visit before: the content of a source cannot be compared, so it is stale, and the hint names the way out.
    let other = project("f7c");
    settle(&other);
    chmod(&other.path().join("use.ts"));
    let err = call(&host(other.path(), |_| {}), "code.exports", json!({ "file": "b.ts" })).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale", "{err:?}");
    assert!(err.fields["hint"].as_str().unwrap().contains("touch"), "{err:?}");
    set_mtime(&other.path().join(DEFAULT_CODE_GRAPH), later(60));
    assert!(call(&host(other.path(), |_| {}), "code.exports", json!({ "file": "b.ts" })).is_ok());
}

/// A graph for one file `lib.ts` that declares `names` on one line, as kg keeps only the first.
fn declarators_project(n: usize) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let list: Vec<String> = (0..n).map(|i| format!("a{i} = {i}")).collect();
    fs::write(dir.path().join("lib.ts"), format!("export const {}\n", list.join(", "))).unwrap();
    let graph = json!({
        "nodes": [
            { "id": "lib", "label": "lib.ts", "source_file": "lib.ts", "source_location": "L1" },
            { "id": "lib_a0", "label": "a0", "source_file": "lib.ts", "source_location": "L1" }
        ],
        "edges": [
            { "source": "lib", "target": "lib_a0", "relation": "defines", "source_file": "lib.ts", "source_location": "L1" }
        ]
    });
    let path = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, serde_json::to_vec(&graph).unwrap()).unwrap();
    set_mtime(&path, later(60));
    dir
}

#[test]
fn r4_a_file_with_very_many_declarators_keeps_to_the_deadline_and_to_cancellation() {
    let dir = declarators_project(40_000);
    let h = host(dir.path(), |c| c.hooks.truncate_kb = 64 * 1024);
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    let ctx = CallContext::new(Instant::now() + Duration::from_secs(2), &cancel);
    let _ = h.call("code.exports", json!({}), &ctx);
    assert!(start.elapsed() < Duration::from_secs(6), "the deadline was kept to {:?}", start.elapsed());
    let dir = declarators_project(40_000);
    let h = host(dir.path(), |c| c.hooks.truncate_kb = 64 * 1024);
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
        let _ = h.call("code.exports", json!({}), &ctx);
    });
    assert!(start.elapsed() < Duration::from_secs(4), "cancellation took {:?}", start.elapsed());
}

#[test]
fn r4_importers_keep_the_kind_and_every_statement() {
    let dir = project_in("r4", "side");
    let h = host(dir.path(), |_| {});
    let result = call(&h, "code.importers", json!({ "file": "lib.ts" })).unwrap();
    assert_eq!(
        result["importers"],
        json!([
            { "file": "use.ts", "line": 1, "kind": "import" },
            { "file": "use.ts", "line": 2, "kind": "import" },
            { "file": "use.ts", "line": 3, "kind": "re_export" }
        ]),
        "{result}"
    );
}

#[test]
fn r4_aliases_of_module_and_computed_members_are_commonjs_and_esm_syntax_is_esm() {
    let dir = project_in("r4", "cjs");
    let h = host(dir.path(), |_| {});
    let all = call(&h, "code.exports", json!({})).unwrap();
    assert_eq!(symbols(&all), ["esm.ts:answer", "esm.ts:load"], "{all}");
    assert_eq!(all["skipped"][0]["reason"], "commonjs", "{all}");
    assert_eq!(all["skipped"][0]["files"], 2, "{all}");
    for symbol in ["alias.js:foo", "computed.js:foo"] {
        if let Ok(result) = call(&h, "code.references", json!({ "symbol": symbol })) {
            assert!(result.get("exported").is_none(), "{symbol}: {result}");
        }
    }
}

#[test]
fn r4_a_package_of_the_project_beside_an_external_one_is_not_a_deleted_manifest() {
    let dir = project("f7c");
    let path = dir.path().join("use.ts");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{text}import vitest from \"vitest\"\n")).unwrap();
    assert!(call(&host(dir.path(), |_| {}), "code.exports", json!({ "file": "a.ts" })).is_ok());
}

#[path = "code_round2/graph_inputs.rs"]
mod graph_inputs;
#[path = "code_round2/shared_ids.rs"]
mod shared_ids;
