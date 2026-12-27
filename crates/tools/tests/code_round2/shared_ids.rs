//! Collisions in graphs written by the JavaScript builder. See fixtures/r2/PROVENANCE.md.
use super::*;

fn importers(h: &ToolHost, file: &str) -> Value {
    call(h, "code.importers", json!({ "file": file })).unwrap()
}

#[test]
fn the_statement_decides_between_identical_export_names() {
    // kg merged both the file and its declaration. Only the source tells which one was imported.
    let dir = project("shared/names");
    let h = host(dir.path(), |_| {});
    let first = "src/foo-bar.ts";
    let second = "src/foo_bar.ts";
    assert_eq!(importers(&h, first)["importers"], json!([]));
    let found = importers(&h, second);
    assert_complete(&found);
    assert_eq!(found["importers"], json!([{ "file": "client.ts", "line": 1, "kind": "import" }]));
    assert_eq!(refs(&references(&h, "src/foo-bar.ts:foo")), []);
    let used = references(&h, "src/foo_bar.ts:foo");
    assert_eq!(refs(&used), [reference("client.ts", 1, "import")]);
    assert_eq!(used["incomplete"], json!(["calls"]));
    let both = exports(&h, "src");
    assert_eq!(status_of(&both, "src/foo-bar.ts:foo"), "unreferenced", "{both}");
    assert_eq!(status_of(&both, "src/foo_bar.ts:foo"), "used", "{both}");
    assert_eq!(symbols(&exports(&h, second)), ["src/foo_bar.ts:foo"]);
}

#[test]
fn roots_include_a_script_even_when_it_left_no_path_in_the_graph() {
    let dir = project("shared/names");
    let h = host(dir.path(), |_| {});
    let all = call(&h, "code.exports", json!({})).unwrap();
    assert_eq!(symbols(&all), ["src/foo-bar.ts:foo", "src/foo_bar.ts:foo"]);
    for root in [".", "./"] {
        assert_eq!(exports(&h, root), all);
    }
}

#[test]
fn a_package_edge_can_name_the_only_file_even_when_a_symbol_has_its_id() {
    let dir = project("shared/api");
    let h = host(dir.path(), |_| {});
    let file = "src/api/users.ts";
    let found = importers(&h, file);
    assert_complete(&found);
    assert_eq!(
        found["importers"],
        json!([
            { "file": "package.ts", "line": 1, "kind": "import" },
            { "file": "relative.ts", "line": 1, "kind": "import" }
        ])
    );
    assert_eq!(refs(&references(&h, "src/api.ts:users")), []);
    let list = references(&h, "src/api/users.ts:list");
    assert_eq!(
        refs(&list),
        [
            reference("package.ts", 1, "import"),
            reference("package.ts", 2, "call"),
            reference("relative.ts", 1, "import"),
            reference("relative.ts", 2, "call"),
        ]
    );
    assert_eq!(list["incomplete"], json!(["repeated_calls"]));
}

#[test]
fn a_package_edge_without_a_unique_target_reports_the_gap_for_both_files() {
    let dir = project("shared/package");
    let h = host(dir.path(), |_| {});
    for (file, symbol) in [("src/foo-bar.ts", "src/foo-bar.ts:foo"), ("src/foo_bar.ts", "src/foo_bar.ts:bar")]
    {
        let found = importers(&h, file);
        assert_eq!(found["importers"], json!([]), "{found}");
        assert_eq!(found["coverage"], json!({"complete":false,"reasons":[{"reason":"shared_id","files":1}]}));
        let result = exports(&h, file);
        assert_eq!(status_of(&result, symbol), "uncertain", "{result}");
        assert_eq!(result["exports"][0]["reason"], "graph_edge", "{result}");
        let used = references(&h, symbol);
        assert!(refs(&used).is_empty(), "{used}");
        assert_eq!(used["uncertain"], json!([{"file":"client.ts","reason":"graph_edge"}]));
    }
    assert_complete(&importers(&h, "client.ts"));
}

#[test]
fn a_commonjs_module_call_is_not_a_call_of_the_symbol_with_its_id() {
    let dir = project("shared/module");
    let h = host(dir.path(), |_| {});
    let result = references(&h, "bench.ts:worker");
    assert!(refs(&result).is_empty(), "{result}");
    assert_eq!(importers(&h, "bench.worker.js")["importers"][0]["file"], "client.js");
}

#[test]
fn definitions_from_two_files_that_share_a_symbol_id_stay_apart() {
    let dir = project("shared/merged");
    let h = host(dir.path(), |_| {});
    let result = references(&h, "a/b.ts:c_d");
    assert!(refs(&result).is_empty(), "{result}");
    let other = references(&h, "a/b_c.ts:d");
    assert_eq!(refs(&other), [reference("client.ts", 1, "import")]);
    assert_eq!(other["incomplete"], json!(["calls"]));
    let all = exports(&h, "a");
    assert_eq!(status_of(&all, "a/b.ts:c_d"), "unreferenced", "{all}");
    assert_eq!(status_of(&all, "a/b_c.ts:d"), "used", "{all}");
}

#[test]
fn a_caller_address_belongs_to_the_file_of_the_statement() {
    let dir = project("one-id");
    let h = host(dir.path(), |_| {});
    let result = references(&h, "lib.ts:work");
    assert_eq!(result["references"][1], json!({"file":"bench.worker.ts","kind":"call","line":2}));
}

#[test]
fn a_skipped_declaration_has_no_record_of_calls() {
    let dir = project("f9");
    let h = host(dir.path(), |_| {});
    assert_eq!(references(&h, "a.ts:foo")["incomplete"], json!(["calls"]));
}

#[test]
fn a_hidden_twin_does_not_give_its_edges_or_its_name_to_the_visible_file() {
    let dir = project("shared/names");
    for (visible, hidden, imported) in
        [("src/foo-bar.ts", "src/foo_bar.ts", false), ("src/foo_bar.ts", "src/foo-bar.ts", true)]
    {
        let h =
            host(dir.path(), |c| c.allow.read = vec![".planning".into(), "client.ts".into(), visible.into()]);
        let used = references(&h, &format!("{visible}:foo"));
        let found = importers(&h, visible);
        let all = call(&h, "code.exports", json!({})).unwrap();
        for answer in [&used, &found, &all] {
            assert!(!answer.to_string().contains(hidden), "{answer}");
            assert_eq!(coverage_reasons(answer), ["unreadable_files"]);
        }
        assert_eq!(found["importers"].as_array().unwrap().len(), usize::from(imported), "{found}");
        assert_eq!(refs(&used).len(), usize::from(imported), "{used}");
        assert_eq!(symbols(&all), [format!("{visible}:foo")]);
    }
}

#[test]
fn the_guide_explains_every_reason() {
    let guide = include_str!("../../../../docs/code.md");
    let source = include_str!("../../src/code/mod.rs");
    // The declarations only say that a reason is a string, so the guide is the one place that lists them.
    for reason in [
        "dynamic_import",
        "namespace_import",
        "unresolved_import",
        "ambiguous_import",
        "importer_unparsed",
        "graph_edge",
        "name_mentioned",
        "coverage_incomplete",
        "unparsed_exports",
        "parse_error",
        "unreadable_files",
        "unindexed_files",
        "unreadable_directories",
        "shared_id",
        "calls",
        "repeated_calls",
    ] {
        assert!(source.contains(&format!("\"{reason}\"")), "no answer gives {reason}");
        assert!(
            guide.contains(&format!("`{reason}`")) || guide.contains(&format!("\"{reason}\"")),
            "{reason}"
        );
    }
    assert!(!source.contains("importer_unscanned") && !guide.contains("importer_unscanned"));
}
