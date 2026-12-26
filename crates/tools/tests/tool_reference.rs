use std::sync::Arc;

use ader_config::{Config, NetRule};
use ader_tools::{register_code, CatalogBuilder};

#[test]
fn script_reference_covers_the_catalog_with_network_and_code_tools() {
    let mut builder = CatalogBuilder::with_builtins();
    register_code(&mut builder);
    let mut config = Config::default();
    config.allow.net.push(NetRule::parse("example.org").unwrap());
    let catalog = Arc::new(builder.build().unwrap()).for_config(&config).unwrap();

    let table =
        include_str!("../../../docs/tools.md").split("\n\n").find(|block| block.starts_with('|')).unwrap();
    let mut documented: Vec<_> = table
        .lines()
        .filter_map(|row| row.split('|').nth(1)?.trim().strip_prefix("`tools.")?.strip_suffix('`'))
        .collect();
    documented.sort_unstable();
    assert_eq!(documented, catalog.ids());
}
