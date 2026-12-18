//! Round 5 of `tools.code.*` (draht-dev/ader#22): the exports of a file come from a real parser, and the
//! cache the freshness check keeps is written without following a link. Graphs here are minimal ones written
//! by the test (a file node per file, a `defines` edge per symbol), as the sources are what is under test.

use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::Path;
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

fn later(seconds: u64) -> SystemTime {
    SystemTime::now() + Duration::from_secs(seconds)
}

fn set_mtime(path: &Path, when: SystemTime) {
    File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
}

/// The fixture `r2/<name>`: its sources, and its graph written after every source.
fn fixture(name: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let from = Path::new(FIXTURES).join("r2").join(name);
    for entry in fs::read_dir(&from).unwrap() {
        let entry = entry.unwrap();
        let file = entry.file_name();
        if file == "graph.json" || file == "PROVENANCE.md" {
            continue;
        }
        fs::copy(entry.path(), dir.path().join(&file)).unwrap();
    }
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::copy(from.join("graph.json"), &graph).unwrap();
    set_mtime(&graph, later(60));
    dir
}

/// A project of `files`; `symbols` are `(file, name, line)` that the graph defines. No other edge.
fn inline(files: &[(&str, &str)], symbols: &[(&str, &str, u32)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for (file, text) in files {
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        let base = file.rsplit('/').next().unwrap();
        nodes.push(
            json!({ "id": format!("f_{file}"), "label": base, "source_file": file, "source_location": "L1" }),
        );
    }
    for (file, name, line) in symbols {
        let id = format!("s_{file}_{name}");
        nodes.push(json!({
            "id": id, "label": name, "source_file": file, "source_location": format!("L{line}")
        }));
        edges.push(json!({
            "source": format!("f_{file}"), "target": id, "relation": "defines",
            "source_file": file, "source_location": format!("L{line}")
        }));
    }
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::write(&graph, serde_json::to_vec(&json!({ "nodes": nodes, "edges": edges })).unwrap()).unwrap();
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

fn exports_of(dir: &Path, file: &str) -> Value {
    call(&host(dir, |_| {}), "code.exports", json!({ "file": file })).unwrap()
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

fn entry<'a>(result: &'a Value, symbol: &str) -> &'a Value {
    result["exports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["symbol"] == symbol)
        .unwrap_or_else(|| panic!("{symbol} is not listed in {result}"))
}

/// The names `lib.ts` exports, as the parser reads `text`.
fn names(text: &str) -> Vec<String> {
    let dir = inline(&[("lib.ts", text)], &[]);
    symbols(&exports_of(dir.path(), "lib.ts")).into_iter().map(|s| s.replace("lib.ts:", "")).collect()
}

#[test]
fn r5_the_declarators_of_node_are_the_exports() {
    // The probes of the review, each against what Node reports for the module.
    assert_eq!(names("export const value = 1\nconsole.log(value), Math.random()\n"), ["value"]);
    assert_eq!(names("export const one =\n  async () => 1, two = 2\n"), ["one", "two"]);
    assert_eq!(names("export const a = 1, b = 2\nfunction g() {}\nconst c = 3, d = 4\n"), ["a", "b"]);
    assert_eq!(names("export const a = 1,\n  b = 2\nclass K {}\nconst c = 3, d = 4\n"), ["a", "b"]);
    assert_eq!(names("export const m = new Map<string, number>(), n = 2\n"), ["m", "n"]);
    assert_eq!(
        names("export const r: Record<string, Processor<any>> = {}, s = 1\ninterface Processor<T> {}\n"),
        ["r", "s"]
    );
    assert_eq!(names("export const x = (a < b), y = (c > d), z = 3\n"), ["x", "y", "z"]);
}

#[test]
fn r5_every_form_of_export_default_is_one_default() {
    let one = |text: &str| names(text);
    // An expression is not a name of the file: `make` and `a` are not exported.
    assert_eq!(one("function make() { return 1 }\nexport default make\n()\n"), ["default"]);
    assert_eq!(one("const a = 1\nexport default (a)\n"), ["default"]);
    assert_eq!(one("export default 42\n"), ["default"]);
    assert_eq!(one("export default { a: 1 }\n"), ["default"]);
    assert_eq!(one("export default () => 1\n"), ["default"]);
    assert_eq!(one("export default function () {}\n"), ["default"]);
    assert_eq!(one("export default class {}\n"), ["default"]);
    // A name that is declared stays that name.
    assert_eq!(one("export default function named() {}\n"), ["named"]);
    assert_eq!(one("export default class Named {}\n"), ["Named"]);
    assert_eq!(one("export default interface Shape { a: 1 }\n"), ["Shape"]);
    // `async` is a local here, and `export default async` exports it.
    assert_eq!(one("const async = 1\nexport default async\n"), ["async"]);
    assert_eq!(one("const thing = 1\nexport default thing\n"), ["thing"]);
}

#[test]
fn r5_export_forms_of_typescript_are_all_read() {
    assert_eq!(
        names(
            "export declare const d: number\nexport declare function f(a: string): void\n\
             export enum E { A }\nexport const enum CE { B }\nexport namespace N { export const inner = 1 }\n\
             export declare namespace M {}\nexport abstract class C {}\nexport type T = string\n\
             export interface I {}\nexport function over(a: string): void\nexport function over(a: number): void\n\
             export function over(a: any): void {}\n"
        ),
        ["C", "CE", "E", "I", "M", "N", "T", "d", "f", "over"]
    );
    // Renames, string names and re-exported types.
    assert_eq!(names("const a = 1, b = 2\nexport { a as c, b, type T }\ninterface T {}\n"), ["T", "a", "b"]);
}

#[test]
fn r5_destructuring_of_any_depth_gives_the_bound_names() {
    let dir = inline(
        &[("lib.ts", "export const { a, b: { c, d: [e, , ...f] }, g = 1, ...h } = obj, [i, { j }] = arr\n")],
        &[],
    );
    let result = exports_of(dir.path(), "lib.ts");
    assert_eq!(
        symbols(&result),
        ["lib.ts:a", "lib.ts:c", "lib.ts:e", "lib.ts:f", "lib.ts:g", "lib.ts:h", "lib.ts:i", "lib.ts:j"],
        "{result}"
    );
    assert_eq!(entry(&result, "lib.ts:c")["kind"], "const", "{result}");
    assert_eq!(entry(&result, "lib.ts:c")["line"], 1, "{result}");
    assert!(result["uncertain"].as_array().unwrap().is_empty(), "{result}");
}

#[test]
fn r5_a_computed_key_in_an_exported_pattern_makes_the_file_uncertain_even_when_all_is_used() {
    let dir = inline(
        &[
            ("lib.ts", "export const { [key]: v, w } = obj\n"),
            ("use.ts", "import { v, w } from \"./lib\"\nconsole.log(v, w)\n"),
        ],
        &[("lib.ts", "w", 1), ("lib.ts", "v", 1)],
    );
    let result = exports_of(dir.path(), "lib.ts");
    assert_eq!(entry(&result, "lib.ts:v")["status"], "used", "{result}");
    assert_eq!(
        result["uncertain"],
        json!([{ "file": "lib.ts", "reasons": ["unparsed_exports"], "symbols": 0 }]),
        "{result}"
    );
    let refs = call(&host(dir.path(), |_| {}), "code.references", json!({ "symbol": "lib.ts:w" })).unwrap();
    assert!(refs.get("exported").is_none(), "{refs}");
    assert!(refs["uncertain"].to_string().contains("unparsed_exports"), "{refs}");
}

#[test]
fn r5_an_export_clause_that_names_nothing_is_file_level_uncertainty() {
    let dir = inline(
        &[
            ("lib.ts", "export const used = 1\nexport { missing }\n"),
            ("use.ts", "import { used } from \"./lib\"\nconsole.log(used)\n"),
        ],
        &[("lib.ts", "used", 1)],
    );
    let result = exports_of(dir.path(), "lib.ts");
    assert_eq!(entry(&result, "lib.ts:used")["status"], "used", "{result}");
    assert_eq!(result["uncertain"][0]["reasons"], json!(["unparsed_exports"]), "{result}");
    assert_eq!(result["uncertain"][0]["file"], "lib.ts", "{result}");
}

#[test]
fn r5_a_file_that_does_not_parse_is_uncertain_and_has_no_unreferenced_export() {
    let dir = inline(
        &[("lib.ts", "export const a = ;\nexport function b() {}\n")],
        &[("lib.ts", "a", 1), ("lib.ts", "b", 2)],
    );
    let h = host(dir.path(), |_| {});
    let result = call(&h, "code.exports", json!({ "file": "lib.ts" })).unwrap();
    assert_eq!(result["uncertain"][0]["reasons"], json!(["parse_error"]), "{result}");
    assert!(
        result["exports"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["status"] == "uncertain" && e["reason"] == "parse_error"),
        "{result}"
    );
    let only = call(&h, "code.exports", json!({ "unreferenced": true })).unwrap();
    assert_eq!(only["exports"], json!([]), "{only}");
    let refs = call(&h, "code.references", json!({ "symbol": "lib.ts:b" })).unwrap();
    assert!(refs.get("exported").is_none(), "{refs}");
    assert!(refs["uncertain"].to_string().contains("parse_error"), "{refs}");
}

#[test]
fn r5_nesting_that_no_parser_can_walk_is_a_parse_error_not_an_abort() {
    let n = 60_000;
    let text = format!("export const {}x{} = source\n", "{".repeat(n), "}".repeat(n));
    let dir = inline(&[("lib.ts", text.as_str())], &[("lib.ts", "x", 1)]);
    let result = exports_of(dir.path(), "lib.ts");
    assert_eq!(result["uncertain"][0]["reasons"], json!(["parse_error"]), "{result}");
    assert!(result["exports"].as_array().unwrap().iter().all(|e| e["status"] != "unreferenced"), "{result}");
}

#[test]
fn r5_a_left_deep_chain_is_not_a_stack_overflow() {
    // The parser reads these in a loop, so their depth is not the depth of the brackets.
    for text in [
        format!("export const x = a{}\n", "+a".repeat(150_000)),
        format!("export const x = a{}\n", ".b".repeat(150_000)),
        format!("export const x = a{}\n", "?.b".repeat(100_000)),
    ] {
        let dir = inline(&[("lib.ts", text.as_str())], &[("lib.ts", "x", 1)]);
        // Read or refused, but the process is there to say which.
        assert!(call(&host(dir.path(), |_| {}), "code.exports", json!({ "file": "lib.ts" })).is_ok());
    }
}

#[test]
fn r5_a_free_module_or_exports_is_commonjs_and_a_bound_one_is_not() {
    let skipped = |text: &str| {
        let dir = inline(&[("lib.ts", text)], &[("lib.ts", "foo", 1)]);
        let result = call(&host(dir.path(), |_| {}), "code.exports", json!({})).unwrap();
        result["skipped"].as_array().unwrap().iter().any(|s| s["reason"] == "commonjs")
    };
    // ESM syntax beside an alias of `module` is still CommonJS: the exports cannot be listed.
    assert!(skipped("export {}\nconst m = module\nm.exports = { foo }\nfunction foo() {}\n"));
    assert!(skipped("export const x = 1\nexports.foo = 1\n"));
    assert!(skipped("function foo() {}\nmodule.exports = { foo }\n"));
    assert!(skipped("export = foo\nfunction foo() {}\n"));
    assert!(!skipped("export function foo(module) { return module.exports }\n"));
    assert!(!skipped("export function foo() { const exports = {}; exports.a = 1; return exports }\n"));
    let dir =
        inline(&[("lib.ts", "export {}\nconst m = module\nm.exports = { foo }\n")], &[("lib.ts", "foo", 3)]);
    let refs = call(&host(dir.path(), |_| {}), "code.references", json!({ "symbol": "lib.ts:foo" })).unwrap();
    assert!(refs.get("exported").is_none(), "{refs}");
}

#[test]
fn r5_the_real_kinds_of_declarations_are_reported() {
    let dir = inline(
        &[(
            "lib.ts",
            "export const a = 1\nexport let b = 2\nexport var c = 3\nexport function d() {}\nexport class E {}\n\
             export interface F {}\nexport type G = 1\nexport enum H { X }\nexport namespace I {}\n",
        )],
        &[("lib.ts", "a", 1), ("lib.ts", "d", 4)],
    );
    let result = exports_of(dir.path(), "lib.ts");
    for (symbol, kind) in [
        ("a", "const"),
        ("b", "let"),
        ("c", "var"),
        ("d", "function"),
        ("E", "class"),
        ("F", "interface"),
        ("G", "type"),
        ("H", "enum"),
        ("I", "namespace"),
    ] {
        assert_eq!(entry(&result, &format!("lib.ts:{symbol}"))["kind"], kind, "{result}");
    }
}

// The cache of the freshness check.

/// A project whose first visit leaves a cache: a visit that finds the project as the graph saw it, which has its
/// `.ader` by the time the graph is made (a state directory made later is a change of the project's directory).
fn visited() -> TempDir {
    visited_with(|dir| fs::create_dir(dir.join(".ader")).unwrap())
}

/// [`visited`], with `prepare` run on the project before the graph is stamped.
fn visited_with(prepare: impl FnOnce(&Path)) -> TempDir {
    let dir = fixture("f7c");
    prepare(dir.path());
    std::thread::sleep(Duration::from_millis(60));
    set_mtime(&dir.path().join(DEFAULT_CODE_GRAPH), SystemTime::now());
    std::thread::sleep(Duration::from_millis(60));
    dir
}

fn visit(dir: &Path) {
    let r = call(&host(dir, |_| {}), "code.exports", json!({ "file": "b.ts" }));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn r5_a_linked_state_directory_is_neither_read_nor_written() {
    let outside = tempfile::tempdir().unwrap();
    let dir = visited_with(|dir| symlink(outside.path(), dir.join(".ader")).unwrap());
    visit(dir.path());
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0, "nothing was written through the link");
    assert!(fs::symlink_metadata(dir.path().join(".ader")).unwrap().file_type().is_symlink());
    // The cache outside is not read either: a seal planted there cannot make a changed file look unchanged.
    fs::write(outside.path().join("code-seen.json"), "{}").unwrap();
    visit(dir.path());
    assert_eq!(fs::read_to_string(outside.path().join("code-seen.json")).unwrap(), "{}");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
}

#[test]
fn r5_a_linked_temporary_name_is_not_followed() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim");
    fs::write(&victim, "precious").unwrap();
    let dir = visited_with(|dir| {
        fs::create_dir(dir.join(".ader")).unwrap();
        symlink(&victim, dir.join(format!(".ader/code-seen.{}.tmp", std::process::id()))).unwrap();
    });
    visit(dir.path());
    assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
}

#[test]
fn r5_a_linked_final_name_is_not_followed() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim");
    fs::write(&victim, "precious").unwrap();
    let dir = visited_with(|dir| {
        fs::create_dir(dir.join(".ader")).unwrap();
        symlink(&victim, dir.join(".ader/code-seen.json")).unwrap();
    });
    visit(dir.path());
    assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
    assert!(fs::symlink_metadata(dir.path().join(".ader/code-seen.json")).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
}

#[test]
fn r5_a_manifest_the_policy_now_denies_is_coverage_and_is_never_named() {
    let dir = visited();
    visit(dir.path());
    assert!(dir.path().join(".ader/code-seen.json").is_file(), "the first visit left its seals");
    let narrow = host(dir.path(), |c| {
        c.allow.read = vec!["a.ts".into(), "b.ts".into(), "use.ts".into(), ".planning/codebase".into()];
    });
    let result = call(&narrow, "code.exports", json!({ "file": "b.ts" })).unwrap_or_else(|e| {
        panic!("a manifest that is denied now is not gone: {e:?}");
    });
    assert_eq!(result["coverage"]["complete"], false, "{result}");
    assert!(!result.to_string().contains("package.json"), "{result}");
}

#[test]
fn r5_a_package_name_that_resolved_to_a_file_and_does_not_now_is_a_deleted_manifest() {
    // The manifest is gone after the graph was made: that is the freshness rule's, whatever the statements say.
    let dir = visited();
    let path = dir.path().join("use.ts");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{text}import {{ foo as other }} from \"./b\"\n")).unwrap();
    set_mtime(&path, SystemTime::now() - Duration::from_secs(3600));
    std::thread::sleep(Duration::from_millis(60));
    set_mtime(&dir.path().join(DEFAULT_CODE_GRAPH), SystemTime::now());
    std::thread::sleep(Duration::from_millis(60));
    fs::remove_file(dir.path().join("package.json")).unwrap();
    let err = call(&host(dir.path(), |_| {}), "code.exports", json!({ "file": "a.ts" })).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale", "{err:?}");
    // Without the manifest in a project whose graph is as old as it is, the graph's edge that no statement explains
    // is no staleness either: it is what the answer cannot explain.
    let dir = fixture("f7c");
    fs::remove_file(dir.path().join("package.json")).unwrap();
    let result = call(&host(dir.path(), |_| {}), "code.exports", json!({ "file": "a.ts" })).unwrap();
    assert_ne!(result["exports"][0]["status"], "unreferenced", "{result}");
}

#[test]
fn r5_the_description_names_the_search_that_exists() {
    let dir = fixture("f3");
    let h = host(dir.path(), |_| {});
    let text = h.catalog().declarations(usize::MAX);
    assert!(text.contains("exec") || text.contains("fs.read"), "{text}");
}

#[test]
fn r5_the_deadline_and_cancellation_are_kept_between_files_that_each_take_a_while_to_read() {
    let body: Vec<String> = (0..12_000).map(|i| format!("a{i} = {i}")).collect();
    let text = format!("export const {}\n", body.join(", "));
    let names: Vec<String> = (0..300).map(|i| format!("f{i}.ts")).collect();
    let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), text.as_str())).collect();
    let dir = inline(&files, &[]);
    let h = host(dir.path(), |c| c.hooks.truncate_kb = 64 * 1024);
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let ctx = CallContext::new(Instant::now() + Duration::from_millis(500), &cancel);
    let result = h.call("code.exports", json!({}), &ctx);
    assert!(result.is_err(), "a call that cannot finish in time does not answer");
    assert!(started.elapsed() < Duration::from_secs(5), "stopped after {:?}", started.elapsed());
}
