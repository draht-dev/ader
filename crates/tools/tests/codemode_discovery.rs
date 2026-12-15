//! Cases from draht packages/codemode/test/discovery.test.ts (commit in fixtures/codemode/README.md),
//! in ader's dialect: tools are nested members (`tools.mcp.github.get_release`), not `mcp__github__...`.

use ader_tools::{CatalogBuilder, NamespaceInfo, Source, ToolCatalog, ToolEntry};
use serde_json::{json, Value};

fn fixture() -> ToolCatalog {
    let data: Value = serde_json::from_str(include_str!("fixtures/codemode/discovery-catalog.json")).unwrap();
    let mut builder = CatalogBuilder::new();
    for ns in data["namespaces"].as_array().unwrap() {
        let path: Vec<&str> = ns["path"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
        let mut info = NamespaceInfo::new(&path)
            .description(ns["description"].as_str().unwrap_or_default())
            .instructions(ns["instructions"].as_str().unwrap_or_default());
        for alias in ns["aliases"].as_array().into_iter().flatten() {
            info = info.alias(alias.as_str().unwrap());
        }
        builder.add_namespace(info);
    }
    for tool in data["tools"].as_array().unwrap() {
        let path: Vec<&str> =
            tool["namespace"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
        let mut entry = ToolEntry::new(&path, tool["name"].as_str().unwrap(), Source::Mcp)
            .description(tool["description"].as_str().unwrap_or_default())
            .input_schema(tool["inputSchema"].clone());
        if !tool["outputSchema"].is_null() {
            entry = entry.output_schema(tool["outputSchema"].clone());
        }
        builder.add_tool(entry);
    }
    builder.build().unwrap()
}

fn api(catalog: &ToolCatalog, args: &[Value]) -> String {
    catalog.api(args).unwrap()
}

#[test]
fn a_small_namespace_is_shown_whole_under_its_header_in_any_spelling() {
    let catalog = fixture();
    let text = api(&catalog, &[json!("GitHub")]);
    for spelling in ["mcp.github", "mcp__github", "MCP/GitHub", "tools.mcp.github"] {
        assert_eq!(text, api(&catalog, &[json!(spelling)]), "{spelling}");
    }
    assert!(text.contains("// mcp.github\n// Repositories are owner/name."), "{text}");
    assert!(text.contains("/** Get the latest release of a repository. Drafts are left out. */"));
    assert!(
        text.contains("tools.mcp.github.get_release(args: {\n  // Repository, e.g. octo/cat.\n  repo: string;\n}): Promise<{"),
        "{text}"
    );
    assert!(text.contains(concat!(
        "tools.mcp.github.list_issues(args: { repo?: string; state?: \"open\" | \"closed\"; }): ",
        "Promise<{ content: Array<{ text?: string; type: \"text\" | \"image\"; }>; structuredContent?: unknown; }>;"
    )), "{text}");
    assert!(api(&catalog, &[json!("money")]).contains("tools.billing.list_invoices("));
    // The server's own name finds it, without the `mcp` namespace.
    assert!(api(&catalog, &[json!("github.list_issues")]).starts_with("// mcp.github\n"));
}

#[test]
fn a_large_namespace_is_shown_as_an_index_of_its_tool_names() {
    let mut builder = CatalogBuilder::new();
    for index in 0..300 {
        builder.add_tool(
            ToolEntry::new(&["big"], &format!("tool_{index}"), Source::Mcp)
                .description(&format!(
                    "Tool number {index} does a thing with a long description of what exactly it does."
                ))
                .input_schema(json!({"type": "object", "properties": {"id": {"type": "string"}}})),
        );
    }
    let many = builder.build().unwrap();
    let text = api(&many, &[json!("big")]);
    assert!(
        text.starts_with(
            "// big\n// 300 tools, called as tools.big.<name>(args). Signatures, several names at once: \
             api(\"big.tool_0\", \"big.tool_1\"); search: api({ query: \"what you want to do\", namespace: \"big\" }).\n\
             tool_0, tool_1, "
        ),
        "{}",
        &text[..300]
    );
    // An object that is neither a search nor a namespace says what api() takes.
    assert_eq!(
        api(&many, &[json!({"tool": "tool_7"})]),
        "// api() takes tool and namespace names, { query, namespace?, limit? } and { namespace }"
    );
    assert!(api(&many, &[json!("tool_7")]).contains("tools.big.tool_7("));
}

#[test]
fn tools_by_name_show_their_whole_description_and_field_notes() {
    let catalog = fixture();
    let text = api(&catalog, &[json!("billing.list_invoices")]);
    assert_eq!(text, api(&catalog, &[json!("list_invoices")]));
    assert!(text.contains(
        "/**\n * List invoices of an account.\n * Pages hold 10; pass next_cursor for the next page.\n */"
    ));
    assert!(text.contains("// Cents"), "{text}");
}

#[test]
fn a_tool_is_found_by_its_name_within_its_namespace_and_by_every_spelling_that_fits() {
    let tool =
        |ns: &[&str], name: &str| ToolEntry::new(ns, name, Source::Mcp).description(&format!("{name}."));
    let build = |tools: Vec<ToolEntry>| {
        let mut b = CatalogBuilder::new();
        for t in tools {
            b.add_tool(t);
        }
        b.build().unwrap()
    };
    let notes = build(vec![tool(&["notes"], "list"), tool(&["notes"], "read")]);
    for name in ["notes.list", "Notes/list", "notes__list", "list", "tools.notes.list"] {
        assert_eq!(
            api(&notes, &[json!(name)]),
            "// notes\n/** list. */\ntools.notes.list(args: unknown): Promise<unknown>;",
            "{name}"
        );
    }
    // The tool a spelling names by its full path wins: `tools.notes.list()` is not `tools.list()`.
    let with_list = build(vec![tool(&["notes"], "list"), tool(&[], "list")]);
    let text = api(&with_list, &[json!("notes.list")]);
    assert!(text.contains("tools.notes.list(") && !text.contains("tools.list("), "{text}");
    // A bare name that fits tools of several namespaces shows them all.
    let shelves = build(vec![tool(&["notes"], "list"), tool(&["books"], "list")]);
    let both = api(&shelves, &[json!("list")]);
    assert!(both.contains("tools.notes.list(") && both.contains("tools.books.list("), "{both}");
    // `_` is no separator: `notes.list` does not name `notes_list`.
    let single = build(vec![tool(&[], "notes_list")]);
    assert!(api(&single, &[json!("notes.list")]).contains("// no namespace or tool named \"notes.list\""));
}

#[test]
fn a_search_shows_the_first_hits_as_signatures_and_the_rest_one_line_each() {
    let catalog = fixture();
    let text = api(&catalog, &[json!({"query": "repository issues release invoices file"})]);
    assert!(text.contains("// best matches for \"repository issues release invoices file\""), "{text}");
    assert!(text.contains("// full signatures: api(\"<name>\")"));
    assert!(
        text.lines().any(|l| l.contains("(") && l.contains(") — ") && !l.starts_with("tools.")),
        "{text}"
    );
    assert!(api(&catalog, &[json!("latest release")])
        .contains("// no namespace or tool named \"latest release\"; searching instead"));
    assert_eq!(api(&catalog, &[json!({"namespace": "billing"})]), api(&catalog, &[json!("billing")]));
    // A search within a namespace small enough to show whole shows it whole.
    assert_eq!(
        api(&catalog, &[json!({"query": "invoices", "namespace": "billing"})]),
        api(&catalog, &[json!("billing")])
    );
    assert_eq!(
        api(&catalog, &[json!({"query": "x", "namespace": "nope"})]),
        "// no namespace named \"nope\""
    );
    assert!(api(&catalog, &[json!({"query": "kubernetes"})]).contains("// nothing matches \"kubernetes\""));
}

#[test]
fn a_search_hits_short_description_is_shown_whole() {
    let text = api(&fixture(), &[json!({"query": "invoices account", "limit": 1})]);
    assert!(text.contains(
        "/**\n * List invoices of an account.\n * Pages hold 10; pass next_cursor for the next page.\n */"
    ));
}

#[test]
fn a_namespace_does_not_match_its_own_text_when_searching_within_it() {
    // Every tool of the namespace shares the word "repositories" of its instructions; within it
    // that decides nothing. The namespace is too large to be shown whole instead.
    let mut builder = CatalogBuilder::new();
    builder.add_namespace(NamespaceInfo::new(&["mcp", "big"]).instructions("Repositories are owner/name."));
    for index in 0..40 {
        let note = if index == 7 { " Drafts are left out." } else { "" };
        builder.add_tool(
            ToolEntry::new(&["mcp", "big"], &format!("tool_{index}"), Source::Mcp)
                .description(&format!(
                    "{}{note}",
                    "Does a thing with a long description of what it does. ".repeat(4)
                ))
                .input_schema(json!({"type": "object", "properties": {"id": {"type": "string"}}})),
        );
    }
    let catalog = builder.build().unwrap();
    let found = api(&catalog, &[json!({"query": "drafts", "namespace": "big"})]);
    assert!(found.contains("// best matches for \"drafts\" in big"), "{found}");
    assert!(found.contains("tools.mcp.big.tool_7("));
    assert!(
        api(&catalog, &[json!({"query": "owner name", "namespace": "big"})]).contains("// nothing matches")
    );
    // Across namespaces the namespace's text counts.
    assert!(api(&catalog, &[json!({"query": "owner name"})]).contains("// best matches"));
}

#[test]
fn bad_arguments_are_errors_and_the_number_of_names_is_bounded() {
    let catalog = fixture();
    assert!(catalog.api(&[json!(true)]).is_err());
    assert!(catalog.api(&[json!("   ")]).is_err());
    assert!(catalog.api(&[json!("x".repeat(1025))]).is_err());
    assert!(catalog.api(&vec![json!("read"); 33]).is_err());
    assert_eq!(catalog.api(&[]).unwrap(), "");
}
