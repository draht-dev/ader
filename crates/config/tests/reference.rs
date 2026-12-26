use std::path::Path;

#[test]
fn every_config_key_has_a_reference_row_and_a_valid_example() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/reference.md");
    let reference = std::fs::read_to_string(&path).unwrap();
    for field in ader_config::known_fields() {
        let prefix = format!("| `{field}` |");
        let row = reference
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("missing reference row for {field}"));
        // Type, default, example value, description. Check the example as a dotted TOML assignment.
        let example = row.split('|').nth(2).unwrap().trim().trim_matches('`');
        let assignment = format!("{field} = {example}");
        ader_config::Config::parse(&assignment, &path).unwrap_or_else(|e| panic!("{assignment}: {e}"));
    }
}

/// Both files the guide shows, the one with servers and the global one, are taken as they are written there.
#[test]
fn the_files_in_the_mcp_guide_are_valid() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/mcp.md");
    let guide = std::fs::read_to_string(&path).unwrap();
    let files: Vec<&str> = guide.split("```toml\n").skip(1).filter_map(|b| b.split("```").next()).collect();
    assert_eq!(files.len(), 2);
    for file in files {
        ader_config::Config::parse(file, &path).unwrap_or_else(|e| panic!("{file}: {e}"));
    }
}
