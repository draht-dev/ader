//! Findings of the independent review of `tools.code.*` (draht-dev/ader#22), each as a test. The graphs
//! are what `draht-tools kg build` wrote; see `tests/fixtures/review/PROVENANCE.md`.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::{catalog_with_code, code_available, CodeProvider, Source, ToolHost, DEFAULT_CODE_GRAPH};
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

fn set_mtime(path: &Path, when: SystemTime) {
    File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
}

/// The fixture's sources and its graph, the graph written after every source.
fn project(fixture: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let from = Path::new(FIXTURES).join(fixture);
    for entry in fs::read_dir(&from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "graph.json" || name == "PROVENANCE.md" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dir.path().join(&name));
        } else {
            fs::copy(entry.path(), dir.path().join(&name)).unwrap();
        }
    }
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::copy(from.join("graph.json"), &graph).unwrap();
    set_mtime(&graph, later(60));
    dir
}

fn host_with(dir: &Path, redactor: Redactor, tweak: impl FnOnce(&mut Config)) -> Arc<ToolHost> {
    let mut config = Config::default();
    tweak(&mut config);
    let catalog = catalog_with_code(dir, &config).unwrap();
    let provider = CodeProvider::new(dir, &config)
        .unwrap()
        .with_parse_helper(env!("CARGO_BIN_EXE_ader-code-parse").into());
    let host = ToolHost::new(dir.to_path_buf(), &config, redactor.clone()).unwrap();
    let catalog = Arc::new(catalog.sanitized(&redactor).unwrap());
    Arc::new(host.with_catalog(catalog).unwrap().with_provider(Source::Code, Arc::new(provider)))
}

fn host(dir: &Path, tweak: impl FnOnce(&mut Config)) -> Arc<ToolHost> {
    host_with(dir, Redactor::default(), tweak)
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

// Finding 1

fn restricted(dir: &Path) -> Arc<ToolHost> {
    host(dir, |c| c.allow.read = vec!["public".into(), ".planning/codebase".into()])
}

#[test]
fn f01_allow_read_covers_importers_hints_and_symbols() {
    let dir = project("review");
    let h = restricted(dir.path());
    let importers = call(&h, "code.importers", json!({ "file": "public/ok.ts" })).unwrap();
    assert_eq!(importers["importers"], json!([]), "{importers}");
    // `spare` is declared in a readable and an unreadable file: only the readable one exists.
    let err = call(&h, "code.references", json!({ "symbol": "spare" })).unwrap_err();
    assert_eq!(code_of(&err), "bad_symbol");
    let text = format!("{err:?}");
    assert!(text.contains("public/p.ts:spare") && !text.contains("internal"), "{text}");
    // A symbol of an unreadable file behaves as if it did not exist.
    for symbol in ["internal/x.go:Hidden", "internal/hidden.ts:spare"] {
        let err = call(&h, "code.references", json!({ "symbol": symbol })).unwrap_err();
        assert_eq!(code_of(&err), "unknown_symbol", "{symbol}");
        assert!(!err.fields["hint"].as_str().unwrap().contains("internal"), "{err:?}");
    }
    let err = call(&h, "code.importers", json!({ "file": "internal/hidden.ts" })).unwrap_err();
    assert_eq!(code_of(&err), "unknown_file");
    let all = call(&h, "code.exports", json!({})).unwrap();
    assert!(!all.to_string().contains("internal"), "{all}");
    assert_eq!(all["skipped"], json!([{ "reason": "language", "files": 1, "examples": ["public/g.go"] }]));
    // `ok` is called by an unreadable file only: the caller cannot tell that it is used, and must not be
    // told that it is unused. The answer says so, and that the coverage is partial, without naming a path.
    assert_eq!(status_of(&all, "public/ok.ts:ok"), "uncertain");
    assert_eq!(all["coverage"]["complete"], false, "{all}");
    assert!(all["exports"].as_array().unwrap().iter().all(|e| e["status"] != "unreferenced"), "{all}");
}

#[test]
fn f01_a_new_file_outside_the_roots_is_not_named_or_stale() {
    let dir = project("review");
    let h = restricted(dir.path());
    fs::write(dir.path().join("internal/extra.ts"), "export const secretly = 1\n").unwrap();
    set_mtime(&dir.path().join("internal/extra.ts"), later(3600));
    set_mtime(&dir.path().join("internal/hidden.ts"), later(3600));
    let result = call(&h, "code.exports", json!({})).expect("a change outside the roots is not a change");
    assert!(!result.to_string().contains("internal"));
    // Inside the roots the same change is reported, and only that path.
    fs::write(dir.path().join("public/extra.ts"), "export const x = 1\n").unwrap();
    set_mtime(&dir.path().join("public/extra.ts"), later(3600));
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
    assert!(
        err.message.contains("`public/extra.ts` was added") && !err.message.contains("internal"),
        "{err:?}"
    );
}

#[test]
fn f01_code_is_not_registered_when_the_graph_is_outside_allow_read() {
    let dir = project("review");
    let mut config = Config::default();
    config.allow.read = vec!["public".into()];
    assert!(!code_available(dir.path(), &config));
    let catalog = catalog_with_code(dir.path(), &config).unwrap();
    assert!(!catalog.ids().iter().any(|id| id.starts_with("code.")));
    config.allow.read.push(".planning/codebase".into());
    assert!(code_available(dir.path(), &config));
}

// Finding 2

#[test]
fn f02_a_default_import_is_a_use() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    let all = call(&h, "code.exports", json!({ "file": "f2/" })).unwrap();
    for symbol in ["f2/def.js:make", "f2/cls.ts:Widget", "f2/fn.ts:helper"] {
        assert_eq!(status_of(&all, symbol), "used", "{symbol}");
    }
    assert_eq!(status_of(&all, "f2/lonely.ts:lonely"), "unreferenced");
    let result = call(&h, "code.references", json!({ "symbol": "f2/def.js:make" })).unwrap();
    assert_eq!(refs(&result), [reference("f2/use.js", 1, "import")]);
    assert_eq!(result["exported"], true);
}

// Finding 3

#[test]
fn f03_every_re_export_statement_of_a_module_counts() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    let all = call(&h, "code.exports", json!({ "file": "f3/lib.ts" })).unwrap();
    assert_eq!(status_of(&all, "f3/lib.ts:alpha"), "used");
    assert_eq!(status_of(&all, "f3/lib.ts:beta"), "used");
    let beta = call(&h, "code.references", json!({ "symbol": "f3/lib.ts:beta" })).unwrap();
    assert_eq!(refs(&beta), [reference("f3/barrel.ts", 2, "re_export")]);
}

// Finding 4

#[test]
fn f04_namespace_and_require_forms_make_a_module_uncertain() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    for (file, user) in [("f4/a.ts", "f4/ua.ts"), ("f4/b.ts", "f4/ub.ts"), ("f4/c.ts", "f4/uc.ts")] {
        let result = call(&h, "code.exports", json!({ "file": file })).unwrap();
        for name in ["one", "two"] {
            assert_eq!(status_of(&result, &format!("{file}:{name}")), "uncertain", "{file}:{name}");
        }
        assert_eq!(result["uncertain"][0]["file"], file, "{result}");
        let refs = call(&h, "code.references", json!({ "symbol": format!("{file}:one") })).unwrap();
        assert_eq!(refs["uncertain"], json!([{ "file": user, "reason": "namespace_import" }]));
        let unused = call(&h, "code.exports", json!({ "file": file, "unreferenced": true })).unwrap();
        assert_eq!(unused["exports"], json!([]), "{file}");
    }
}

// Finding 5

#[test]
fn f05_text_in_templates_and_comments_is_not_an_export() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    let tpl = call(&h, "code.exports", json!({ "file": "f5/tpl.ts" })).unwrap();
    assert_eq!(symbols(&tpl), ["f5/tpl.ts:keep"]);
    let blk = call(&h, "code.exports", json!({ "file": "f5/blk.ts" })).unwrap();
    assert_eq!(symbols(&blk), ["f5/blk.ts:keepBlk"]);
}

#[test]
fn f05_comments_inside_clauses_do_not_hide_exports() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    let lib = call(&h, "code.exports", json!({ "file": "f5/lib.ts" })).unwrap();
    assert_eq!(status_of(&lib, "f5/lib.ts:alpha"), "used");
    assert_eq!(status_of(&lib, "f5/lib.ts:beta"), "used");
    assert_eq!(status_of(&lib, "f5/lib.ts:gamma"), "unreferenced");
    let used = call(&h, "code.exports", json!({ "file": "f5/dflt.ts" })).unwrap();
    assert_eq!(status_of(&used, "f5/dflt.ts:F"), "used");
    let alone = call(&h, "code.exports", json!({ "file": "f5/dflt2.ts" })).unwrap();
    assert_eq!(status_of(&alone, "f5/dflt2.ts:G"), "unreferenced");
}

// Finding 6

#[test]
fn f06_star_re_exports_pass_only_named_exports() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    let all = call(&h, "code.exports", json!({ "file": "f6/lib.ts" })).unwrap();
    assert_eq!(status_of(&all, "f6/lib.ts:named"), "used");
    assert_eq!(
        status_of(&all, "f6/lib.ts:dflt"),
        "unreferenced",
        "`export *` does not pass the default export"
    );
    assert_eq!(symbols(&all), ["f6/lib.ts:dflt", "f6/lib.ts:keep", "f6/lib.ts:named"]);
    let dflt = call(&h, "code.references", json!({ "symbol": "f6/lib.ts:dflt" })).unwrap();
    assert_eq!(dflt["references"], json!([]));
    let named = call(&h, "code.references", json!({ "symbol": "f6/lib.ts:named" })).unwrap();
    assert_eq!(refs(&named), [reference("f6/b1.ts", 1, "re_export"), reference("f6/b2.ts", 1, "re_export")]);
    let private = call(&h, "code.references", json!({ "symbol": "f6/lib.ts:priv" })).unwrap();
    assert_eq!(private["exported"], false);
    assert_eq!(private["references"], json!([]), "a private function is not re-exported: {private}");
}

// Finding 7

#[test]
fn f07_a_list_the_graph_cannot_complete_says_so() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    let alpha = call(&h, "code.references", json!({ "symbol": "f7/lib.ts:alpha" })).unwrap();
    // kg keeps one call per calling function, however often it calls.
    assert_eq!(alpha["incomplete"], json!(["repeated_calls"]), "{alpha}");
    let beta = call(&h, "code.references", json!({ "symbol": "f3/lib.ts:beta" })).unwrap();
    assert_eq!(beta["incomplete"], json!([]));
}

#[test]
fn f07_a_re_export_cycle_reaches_every_barrel() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    let result = call(&h, "code.references", json!({ "symbol": "f7c/core.ts:alpha" })).unwrap();
    assert_eq!(
        refs(&result),
        [
            reference("f7c/a.ts", 1, "re_export"),
            reference("f7c/a.ts", 2, "re_export"),
            reference("f7c/b.ts", 1, "re_export"),
            reference("f7c/c.ts", 1, "re_export"),
        ]
    );
}

// Finding 8

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git").args(args).current_dir(dir).status().unwrap();
    assert!(status.success(), "git {args:?}");
}

fn add(dir: &Path, rel: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "import { unusedApi } from \"../src/api\"\nexport const x = unusedApi\n").unwrap();
    set_mtime(&path, later(3600));
}

fn is_stale(dir: &Path) -> bool {
    let h = host(dir, |_| {});
    match call(&h, "code.exports", json!({})) {
        Ok(_) => false,
        Err(e) => {
            assert_eq!(code_of(&e), "graph_stale", "{e:?}");
            true
        }
    }
}

/// A new file in a git checkout: where it goes, the ignore file there is, and whether kg indexes it (per
/// `draht-kg.cjs`: `gitFiles`).
struct InGit {
    what: &'static str,
    path: &'static str,
    ignore_file: Option<(&'static str, &'static str)>,
    indexed: bool,
}

const IN_GIT: &[InGit] = &[
    InGit { what: "a hidden directory is indexed", path: ".hidden/use.ts", ignore_file: None, indexed: true },
    InGit {
        what: "a .github directory is indexed",
        path: ".github/use.ts",
        ignore_file: None,
        indexed: true,
    },
    InGit {
        what: "a file excluded by .ignore alone is indexed",
        path: "ignored/use.ts",
        ignore_file: Some((".ignore", "ignored/\n")),
        indexed: true,
    },
    InGit {
        what: "a git-ignored directory is not indexed",
        path: "ignored/use.ts",
        ignore_file: Some((".gitignore", "ignored/\n")),
        indexed: false,
    },
    InGit {
        what: "dist is indexed when git does not ignore it",
        path: "dist/use.ts",
        ignore_file: None,
        indexed: true,
    },
];

#[test]
fn f08_in_a_git_checkout_the_inclusion_is_that_of_git() {
    for case in IN_GIT {
        let dir = project("fresh");
        git(dir.path(), &["init", "-q"]);
        if let Some((name, text)) = case.ignore_file {
            fs::write(dir.path().join(name), text).unwrap();
        }
        add(dir.path(), case.path);
        assert_eq!(is_stale(dir.path()), case.indexed, "{} ({})", case.what, case.path);
    }
}

#[test]
fn f08_outside_git_the_default_excludes_and_hidden_directories_apply() {
    for path in [
        "dist/use.ts",
        "build/use.ts",
        "target/use.ts",
        "vendor/use.ts",
        ".hidden/use.ts",
        "node_modules/p/use.ts",
    ] {
        let dir = project("fresh");
        add(dir.path(), path);
        assert!(!is_stale(dir.path()), "{path} is not indexed by kg");
    }
    // .ignore and .gitignore mean nothing to kg without git, and a hidden file is indexed.
    for (ignore, path) in
        [(".ignore", "gone/use.ts"), (".gitignore", "gone/use.ts"), ("", ".use.ts"), ("", "deep/er/use.ts")]
    {
        let dir = project("fresh");
        if !ignore.is_empty() {
            fs::write(dir.path().join(ignore), "gone/\n").unwrap();
        }
        add(dir.path(), path);
        assert!(is_stale(dir.path()), "{path} with {ignore:?} is indexed by kg");
    }
}

/// The inclusion rules above are read off `draht-kg.cjs`; this asks the real `draht-tools`.
/// `cargo test -- --ignored` with `draht-tools` on PATH.
#[test]
#[ignore = "needs draht-tools on PATH"]
fn f08_the_staleness_walk_agrees_with_draht_tools_kg_build() {
    let candidates = [
        ".hidden/use.ts",
        ".github/use.ts",
        "ignored/use.ts",
        "dist/use.ts",
        "build/use.ts",
        "target/use.ts",
        "vendor/use.ts",
        "node_modules/p/use.ts",
        ".use.ts",
        "deep/er/use.ts",
        "src/UP.TS",
        "link/use.ts",
        "tmp/use.ts",
        ".planning/use.ts",
        "coverage/use.ts",
        "use.test.ts",
        "x.d.ts",
        "src/other.py",
    ];
    for in_git in [false, true] {
        for ignore in [None, Some(".ignore"), Some(".gitignore")] {
            for path in candidates {
                let dir = project("fresh");
                let root = dir.path();
                let graph = root.join(DEFAULT_CODE_GRAPH);
                if in_git {
                    git(root, &["init", "-q"]);
                    git(root, &["add", "-A"]);
                }
                if let Some(ignore) = ignore {
                    let dir_of = path.split('/').next().unwrap();
                    fs::write(root.join(ignore), format!("{dir_of}/\n")).unwrap();
                }
                let before = fs::read_to_string(&graph).unwrap();
                add(root, path);
                let built = Command::new("draht-tools")
                    .args(["kg", "build", "--quiet"])
                    .current_dir(root)
                    .status()
                    .unwrap();
                assert!(built.success());
                let after: Value = serde_json::from_slice(&fs::read(&graph).unwrap()).unwrap();
                let indexed: BTreeSet<&str> = after["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|n| n["source_file"].as_str())
                    .collect();
                fs::write(&graph, before).unwrap();
                set_mtime(&graph, later(1800));
                assert_eq!(
                    is_stale(root),
                    indexed.contains(path),
                    "{path}, git: {in_git}, ignore file: {ignore:?}"
                );
            }
        }
    }
}

// Finding 9

fn edited_graph(edit: impl FnOnce(&mut Value)) -> TempDir {
    let dir = project("review");
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    let mut value: Value = serde_json::from_slice(&fs::read(&graph).unwrap()).unwrap();
    edit(&mut value);
    fs::write(&graph, serde_json::to_vec(&value).unwrap()).unwrap();
    set_mtime(&graph, later(60));
    dir
}

#[test]
fn f09_a_graph_with_a_dangling_edge_is_invalid() {
    let dir = edited_graph(|g| {
        let edges = g["edges"].as_array_mut().unwrap();
        let edge = edges.iter_mut().find(|e| e["relation"] == "imports").unwrap();
        edge["target"] = json!("no_such_node");
    });
    let h = host(dir.path(), |_| {});
    for (function, args) in
        [("code.exports", json!({})), ("code.importers", json!({ "file": "public/ok.ts" }))]
    {
        let err = call(&h, function, args).unwrap_err();
        assert_eq!(code_of(&err), "graph_invalid", "{err:?}");
    }
}

#[test]
fn f09_an_incomplete_node_with_a_dangling_definition_is_invalid() {
    let dir = edited_graph(|g| {
        *g = json!({
            "nodes": [
                { "id": "a", "label": "a.ts", "source_file": "a.ts", "source_location": "L1" },
                { "id": "b" }
            ],
            "edges": [{ "source": "a", "target": "gone", "relation": "defines", "source_file": "a.ts", "source_location": "L1" }]
        });
    });
    let h = host(dir.path(), |_| {});
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_invalid", "{err:?}");
}

#[test]
fn f09_an_unreadable_graph_file_is_invalid() {
    let dir = project("review");
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    let h = host(dir.path(), |_| {});
    fs::set_permissions(&graph, fs::Permissions::from_mode(0o000)).unwrap();
    if File::open(&graph).is_ok() {
        eprintln!("skipped: permissions do not bind this user");
        return;
    }
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_invalid", "{err:?}");
    fs::set_permissions(&graph, fs::Permissions::from_mode(0o644)).unwrap();
}

// Finding 10

#[test]
fn f10_a_bare_name_declared_twice_is_ambiguous_with_both_addresses() {
    let dir = project("review");
    let h = host(dir.path(), |_| {});
    let err = call(&h, "code.references", json!({ "symbol": "twin" })).unwrap_err();
    assert_eq!(code_of(&err), "ambiguous_symbol");
    let text = format!("{} {}", err.message, err.fields["hint"].as_str().unwrap());
    assert!(text.contains("f10/a.js:twin") && text.contains("f10/b.js:twin"), "{text}");
}

// Findings 11 and 12

const SECRET: &str = "DUMMYKEYDUMMYKEYDUMMYKEYDUMMYKEYDUMMYKEY";

fn secret() -> Redactor {
    Redactor::new([SECRET.to_owned()])
}

/// A project whose `names.ts` has ten functions named after the secret, with a graph that defines them.
fn names_project() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut source = String::new();
    let mut nodes =
        vec![json!({ "id": "f", "label": "names.ts", "source_file": "names.ts", "source_location": "L1" })];
    let mut edges = Vec::new();
    for n in 1..=10 {
        let name = format!("{SECRET}{n}");
        source.push_str(&format!("export function {name}() {{ return 1 }}\n"));
        nodes.push(json!({ "id": format!("s{n}"), "label": name, "source_file": "names.ts", "source_location": format!("L{n}") }));
        edges.push(json!({
            "source": "f", "target": format!("s{n}"), "relation": "defines",
            "source_file": "names.ts", "source_location": format!("L{n}")
        }));
    }
    fs::write(dir.path().join("names.ts"), source).unwrap();
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::write(&graph, serde_json::to_vec(&json!({ "nodes": nodes, "edges": edges })).unwrap()).unwrap();
    set_mtime(&graph, later(60));
    dir
}

#[test]
fn f11_the_limit_applies_to_the_redacted_result() {
    // A secret is at least 16 bytes and its marker 10, so a redactor only shortens a result: the limit is
    // the redacted result's when a result that is over it as it stands is under it with the secret masked.
    let dir = names_project();
    let args = json!({ "file": "names.ts" });
    let plain = host(dir.path(), |c| c.hooks.truncate_kb = 1);
    let err = call(&plain, "code.exports", args.clone()).unwrap_err();
    assert_eq!(err.name, "Violation", "{err:?}");
    assert_eq!(err.fields["rule"], "hooks.truncate_kb");
    let h = host_with(dir.path(), secret(), |c| c.hooks.truncate_kb = 1);
    let ok = call(&h, "code.exports", args).unwrap();
    let text = serde_json::to_string(&ok).unwrap();
    assert!(text.len() <= 1024 && !text.contains(SECRET), "{text}");
    assert!(text.contains("[redacted]1"), "{text}");
    let audit = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(audit.contains("\"outcome\":\"violation\""), "{audit}");
    assert!(!audit.contains(SECRET));
}

/// The graph of a middle-sized project is larger than what a script may read at once.
#[test]
fn f12_the_read_limit_of_scripts_does_not_hold_for_what_ader_reads_itself() {
    let dir = project("review");
    let source = dir.path().join("f3/lib.ts");
    let padding = format!("// {}\n", "x".repeat(60 * 1024));
    let text = fs::read_to_string(&source).unwrap();
    fs::write(&source, format!("{text}{padding}")).unwrap();
    set_mtime(&source, SystemTime::now() - Duration::from_secs(60));
    let wide = call(&host(dir.path(), |_| {}), "code.exports", json!({})).unwrap();
    let h = host(dir.path(), |c| c.budget.max_file_kb = 1);
    assert_eq!(call(&h, "code.exports", json!({})).unwrap(), wide);
    let err = call(&h, "fs.read", json!({ "path": "f3/lib.ts" })).unwrap_err();
    assert_eq!(err.fields["rule"], "budget.max_file_kb");
}

/// More than any file that kg indexes.
#[test]
fn f12_a_graph_or_source_over_its_own_limit_is_a_typed_error() {
    let dir = project("review");
    let source = File::options().append(true).open(dir.path().join("f3/lib.ts")).unwrap();
    // Valid source and JSON even if a limit were accidentally lifted.
    let pad = |mut file: &File, len: u64| {
        use std::io::Read;
        let mut spaces = std::io::repeat(b' ').take(len - file.metadata().unwrap().len());
        std::io::copy(&mut spaces, &mut file).unwrap();
    };
    let original = source.metadata().unwrap().len();
    pad(&source, 8_000_001);
    source.set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
    let h = host(dir.path(), |_| {});
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "source_unreadable", "{err:?}");
    let graph = File::options().append(true).open(dir.path().join(DEFAULT_CODE_GRAPH)).unwrap();
    source.set_len(original).unwrap();
    pad(&graph, (256 << 20) + 1);
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_invalid", "{err:?}");
}

// Non-blocking notes

#[test]
fn the_narrowing_hint_fits_the_function() {
    let dir = project("t9");
    let h = host(dir.path(), |c| c.hooks.truncate_kb = 1);
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert!(err.fields["hint"].as_str().unwrap().contains("`file`"), "{err:?}");
    // `references` takes no `file`: telling the script to pass one would send it into another error.
    let err = call(&h, "code.references", json!({ "symbol": "src/legacy.ts:oldLog" })).unwrap_err();
    assert_eq!(err.name, "Violation", "{err:?}");
    let hint = err.fields["hint"].as_str().unwrap();
    assert!(!hint.contains("pass `file`") && hint.contains("code.importers"), "{hint}");
}
