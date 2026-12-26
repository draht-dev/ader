use std::sync::Arc;

use ader_config::{Config, NetRule};
use ader_tools::{register_code, CatalogBuilder, ToolCatalog};
use serde_json::json;

/// Every function ader itself has.
fn all() -> Arc<ToolCatalog> {
    let mut builder = CatalogBuilder::with_builtins();
    register_code(&mut builder);
    let mut config = Config::default();
    config.allow.net.push(NetRule::parse("example.org").unwrap());
    Arc::new(builder.build().unwrap()).for_config(&config).unwrap()
}

/// What a result means (the `code` of `exec`, say) stands behind the first sentence, which is all that a search shows of
/// a description that is too long.
#[test]
fn a_search_shows_the_whole_description_of_every_function() {
    let catalog = all();
    for entry in catalog.entries() {
        let found = catalog.api(&[json!({ "query": entry.key() })]).unwrap();
        assert!(found.contains(entry.description.trim()), "{}: {found}", entry.key());
    }
}

/// A model that does not know waits for `npm install`.
#[test]
fn the_description_of_exec_says_what_network_a_program_has() {
    let catalog = ToolCatalog::builtin();
    let exec = catalog.entries().iter().find(|entry| entry.key() == "exec").unwrap();
    assert!(exec.description.contains("no network"), "{}", exec.description);
}

#[test]
fn script_reference_covers_the_catalog_with_network_and_code_tools() {
    let catalog = all();

    let table =
        include_str!("../../../docs/tools.md").split("\n\n").find(|block| block.starts_with('|')).unwrap();
    let mut documented: Vec<_> = table
        .lines()
        .filter_map(|row| row.split('|').nth(1)?.trim().strip_prefix("`tools.")?.strip_suffix('`'))
        .collect();
    documented.sort_unstable();
    assert_eq!(documented, catalog.ids());
}
